use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use log::error;

use serde::{Deserialize, Serialize};
use sqlx::Row;
use sqlx::postgres::PgPool;
use sqlx::sqlite::SqlitePool;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc as StdArc;
use tokio::{sync::Semaphore, task::JoinSet};
use tower_http::cors::{Any, CorsLayer};
use utoipa::{IntoParams, OpenApi, ToSchema};
use utoipa_axum::{router::OpenApiRouter, routes};

use crate::constants::EXPECTED_DB_VERSION;
use crate::fmp4::{generate_init_segment, generate_media_segment};
use crate::queries::{metadata, segments};

/// Parse Opus packets from audio data for fMP4 generation
/// Opus packets are stored as 2-byte little-endian length followed by packet data
fn parse_opus_packets(data: &[u8]) -> Result<Vec<Vec<u8>>, String> {
    let mut packets = Vec::new();
    let mut pos = 0;

    while pos + 2 <= data.len() {
        // Read 2-byte little-endian length
        let len = u16::from_le_bytes([data[pos], data[pos + 1]]) as usize;
        pos += 2;

        if pos + len > data.len() {
            break;
        }

        packets.push(data[pos..pos + len].to_vec());
        pos += len;
    }

    if packets.is_empty() {
        return Err("No valid Opus packets found".to_string());
    }

    Ok(packets)
}

/// The first and last byte a `Range` header asks for, out of `total_len`. None
/// when there is no such header, or it is malformed, cannot be satisfied or asks
/// for several ranges: the whole body answers those. A number with a leading `+`
/// is malformed too, but is read as the number.
fn requested_range(headers: &HeaderMap, total_len: u64) -> Option<(u64, u64)> {
    let last = total_len.checked_sub(1)?;
    let range = headers.get(header::RANGE)?.to_str().ok()?;
    let (start, end) = range.strip_prefix("bytes=")?.split_once('-')?;
    let (start, end) = match (start, end) {
        // `-n` is the last n bytes, or all of a body shorter than that
        ("", length) => (total_len.saturating_sub(length.parse().ok()?), last),
        (start, "") => (start.parse().ok()?, last),
        (start, end) => (start.parse().ok()?, end.parse::<u64>().ok()?.min(last)),
    };
    (start <= end).then_some((start, end))
}

/// The answer to a playlist request when no segment of the range exists, because
/// it was deleted or never recorded. Players cannot use an empty playlist.
fn no_segments_in_range() -> Response {
    (StatusCode::NOT_FOUND, "No segments in this range").into_response()
}

/// Playlist entries for Opus `(id, duration_samples)` segments, served from `segment_url`.
///
/// Each link carries where its segment starts in this playlist. A segment does
/// not know that itself: the ones before it can have any length, as the last
/// one of a session is usually shorter.
fn opus_playlist_entries(segment_url: &str, segments: &[(i64, i64)], sample_rate: u32) -> String {
    let mut entries = String::new();
    let mut start_sample = 0;
    for (seg_id, duration_samples) in segments {
        let duration = *duration_samples as f64 / sample_rate as f64;
        entries.push_str(&format!("#EXTINF:{:.3},\n", duration));
        entries.push_str(&format!(
            "{segment_url}/{seg_id}.m4s?start_sample={start_sample}\n"
        ));
        start_sample += duration_samples;
    }
    entries
}

#[derive(Deserialize, IntoParams)]
struct OpusSegmentParams {
    /// Where the segment starts in its playlist, in 48 kHz samples, as the playlist's links give it. Required, except for `init.mp4`
    #[param(nullable = false)]
    start_sample: Option<u64>,
}

// State for audio serving handlers
pub struct AppState {
    pub db_path: PathBuf,
    pub audio_format: String,
    pub pool: SqlitePool,
}

// serve_for_sync moved to serve_record.rs

/// Inspect a single database file via HTTP server
pub fn inspect_audio(
    sqlite_file: PathBuf,
    port: u16,
    immutable: bool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // Verify database exists and is Opus format
    if !sqlite_file.exists() {
        return Err(format!("Database file not found: {}", sqlite_file.display()).into());
    }

    // Warn if immutable mode is enabled
    if immutable {
        eprintln!(
            "WARNING: Immutable mode enabled. Only use this for databases on read-only media"
        );
        eprintln!("WARNING: or network filesystems. Using immutable mode on databases that can be");
        eprintln!("WARNING: modified will cause SQLITE_CORRUPT errors or incorrect query results.");
        eprintln!("WARNING: See: https://www.sqlite.org/uri.html#uriimmutable");
    }

    // Create tokio runtime and run server
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async {
        // Open the database pool
        let pool = if immutable {
            crate::db::open_readonly_connection_immutable(&sqlite_file).await?
        } else {
            crate::db::open_readonly_connection(&sqlite_file).await?
        };

        // Check version first
        let sql = metadata::select_by_key("version");
        let db_version: String = sqlx::query_scalar(&sql)
            .fetch_one(&pool)
            .await
            .map_err(|e| format!("Failed to read version from metadata: {}", e))?;

        if db_version != EXPECTED_DB_VERSION {
            return Err(format!(
                "Unsupported database version: '{}'. This application only supports version '{}'",
                db_version, EXPECTED_DB_VERSION
            )
            .into());
        }

        // Check audio format
        let sql = metadata::select_by_key("audio_format");
        let audio_format: String = sqlx::query_scalar(&sql)
            .fetch_one(&pool)
            .await
            .map_err(|e| format!("Failed to read audio_format from metadata: {}", e))?;

        if audio_format != "opus" && audio_format != "aac" {
            return Err(format!(
                "Only Opus and AAC formats are supported for serving, found: {}",
                audio_format
            )
            .into());
        }

        println!("Starting server for: {}", sqlite_file.display());
        println!("Audio format: {}", audio_format);
        println!("Listening on: http://[::]:{} (IPv4 + IPv6)", port);
        println!("Endpoints:");
        if audio_format == "opus" {
            println!("  GET /api/opus-playlist.m3u8?start_id=<N>&end_id=<N>  - HLS/fMP4 playlist");
            println!("  GET /api/opus-segment/:id.m4s?start_sample=<N>  - fMP4 audio segment");
        } else if audio_format == "aac" {
            println!("  GET /api/playlist.m3u8?start_id=<N>&end_id=<N>  - HLS playlist");
            println!("  GET /api/aac-segment/:id.aac  - AAC audio segment");
        } else {
            return Err("Unsupported audio format in database".into());
        }
        println!("  GET /api/sync/shows  - List available shows for syncing");

        let app_state = StdArc::new(AppState {
            db_path: sqlite_file.clone(),
            audio_format: audio_format.clone(),
            pool,
        });

        let cors = CorsLayer::new()
            .allow_origin(Any)
            .allow_methods(Any)
            .allow_headers(Any);

        let mut api_routes = Router::new()
            .route("/api/mode", get(inspect_mode_handler))
            .route("/api/format", get(format_handler))
            .route("/api/segments/range", get(segments_range_handler))
            .route("/api/metadata", get(metadata_handler))
            .route("/api/sessions", get(sessions_handler))
            .route(
                "/api/session/{section_id}/latest",
                get(session_latest_handler),
            )
            .route(
                "/api/session/{section_id}/estimate_segment",
                get(estimate_segment_handler),
            );

        // Add format-specific routes
        if audio_format == "opus" {
            api_routes = api_routes
                .route("/api/opus-playlist.m3u8", get(opus_hls_playlist_handler))
                .route("/api/opus-segment/{filename}", get(opus_segment_handler));
        } else if audio_format == "aac" {
            api_routes = api_routes
                .route("/api/playlist.m3u8", get(hls_playlist_handler))
                .route("/api/aac-segment/{filename}", get(aac_segment_handler));
        }

        let app = api_routes
            .fallback(crate::web::serve)
            .layer(cors)
            .with_state(app_state);

        let listener = tokio::net::TcpListener::bind(format!("[::]:{}", port))
            .await
            .map_err(|e| format!("Failed to bind to port {}: {}", port, e))?;
        axum::serve(listener, app)
            .await
            .map_err(|e| format!("Server error: {}", e))?;

        Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
    })
}

#[derive(Serialize, ToSchema)]
struct SegmentRange {
    start_id: i64,
    end_id: i64,
}

#[derive(Serialize, ToSchema)]
struct SessionInfo {
    section_id: i64,
    start_id: i64,
    end_id: i64,
    timestamp_ms: i64,
    duration_ms: i64,
}

#[derive(Serialize, ToSchema)]
struct SessionsResponse {
    name: String,
    sessions: Vec<SessionInfo>,
}

#[derive(Serialize, ToSchema)]
struct Metadata {
    unique_id: String,
    name: String,
    audio_format: String,
    bitrate: String,
    sample_rate: String,
    version: String,
    min_id: i64,
    max_id: i64,
}

// HLS playlist handler for AAC format
async fn hls_playlist_handler(
    State(state): State<StdArc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let pool = &state.pool;

    // Get metadata
    let sql = metadata::select_by_key("sample_rate");
    let sample_rate: u32 = match sqlx::query_scalar::<_, String>(&sql).fetch_one(pool).await {
        Ok(sr) => sr.parse().unwrap_or(16000),
        Err(e) => {
            error!("Failed to query sample_rate metadata: {}", e);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Database error: {}", e),
            )
                .into_response();
        }
    };

    // Determine segment range
    let start_id: i64 = params
        .get("start_id")
        .and_then(|s| s.parse().ok())
        .unwrap_or(1);

    let end_id: i64 = if let Some(end_str) = params.get("end_id") {
        end_str.parse().unwrap_or(i64::MAX)
    } else {
        let sql = segments::select_max_id();
        match sqlx::query_scalar::<_, i64>(&sql).fetch_one(pool).await {
            Ok(id) => id,
            Err(e) => {
                error!("Failed to query max segment ID: {}", e);
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Database error: {}", e),
                )
                    .into_response();
            }
        }
    };

    // Query segments using duration_samples
    let sql = segments::select_range_for_playlist(start_id, end_id);
    let rows = match sqlx::query(&sql).fetch_all(pool).await {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Query error: {}", e),
            )
                .into_response();
        }
    };

    if rows.is_empty() {
        return no_segments_in_range();
    }

    let mut playlist = String::from("#EXTM3U\n#EXT-X-VERSION:3\n");
    let mut max_duration = 0.0f64;
    let mut segment_durations = Vec::new();

    for row in rows {
        let seg_id: i64 = row.get(0);
        let duration_samples: i64 = row.get(1);

        let duration = duration_samples as f64 / sample_rate as f64;
        if duration > max_duration {
            max_duration = duration;
        }

        segment_durations.push((seg_id, duration));
    }

    playlist.push_str("#EXT-X-PLAYLIST-TYPE:VOD\n");
    playlist.push_str(&format!(
        "#EXT-X-TARGETDURATION:{}\n",
        max_duration.ceil() as u64
    ));

    for (seg_id, duration) in segment_durations {
        playlist.push_str(&format!("#EXTINF:{:.3},\n", duration));
        playlist.push_str(&format!("/api/aac-segment/{}.aac\n", seg_id));
    }

    playlist.push_str("#EXT-X-ENDLIST\n");

    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
        playlist,
    )
        .into_response()
}

// AAC segment handler for HLS
async fn aac_segment_handler(
    State(state): State<StdArc<AppState>>,
    Path(filename): Path<String>,
    headers: HeaderMap,
) -> impl IntoResponse {
    // Parse segment ID from filename (strip .aac extension)
    let seg_id: i64 = match filename.strip_suffix(".aac").and_then(|s| s.parse().ok()) {
        Some(id) => id,
        None => {
            return (StatusCode::BAD_REQUEST, "Invalid segment filename").into_response();
        }
    };

    let pool = &state.pool;

    let sql = segments::select_audio_by_id(seg_id);
    let audio_data: Vec<u8> = match sqlx::query_scalar(&sql).fetch_optional(pool).await {
        Ok(Some(data)) => data,
        Ok(None) => return (StatusCode::NOT_FOUND, "Segment not found").into_response(),
        Err(e) => {
            error!("Failed to query segment {}: {}", seg_id, e);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Database error: {}", e),
            )
                .into_response();
        }
    };

    let total_len = audio_data.len() as u64;

    // Handle Range requests
    if let Some((start, end)) = requested_range(&headers, total_len) {
        let range_data = audio_data[start as usize..=(end as usize)].to_vec();
        return (
            StatusCode::PARTIAL_CONTENT,
            [
                (header::CONTENT_TYPE, HeaderValue::from_static("audio/aac")),
                (
                    header::CONTENT_RANGE,
                    HeaderValue::from_str(&format!("bytes {}-{}/{}", start, end, total_len))
                        .unwrap(),
                ),
                (
                    header::CONTENT_LENGTH,
                    HeaderValue::from_str(&(end - start + 1).to_string()).unwrap(),
                ),
            ],
            range_data,
        )
            .into_response();
    }

    // Return full segment
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, HeaderValue::from_static("audio/aac")),
            (
                header::CONTENT_LENGTH,
                HeaderValue::from_str(&total_len.to_string()).unwrap(),
            ),
        ],
        audio_data,
    )
        .into_response()
}

// HLS playlist handler for Opus format
async fn opus_hls_playlist_handler(
    State(state): State<StdArc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let pool = &state.pool;

    // Get sample rate (Opus is 48kHz)
    let sql = metadata::select_by_key("sample_rate");
    let sample_rate: u32 = match sqlx::query_scalar::<_, String>(&sql).fetch_one(pool).await {
        Ok(sr) => sr.parse().unwrap_or(48000),
        Err(e) => {
            error!("Failed to query sample_rate metadata: {}", e);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Database error: {}", e),
            )
                .into_response();
        }
    };

    // Determine segment range
    let start_id: i64 = params
        .get("start_id")
        .and_then(|s| s.parse().ok())
        .unwrap_or(1);

    let end_id: i64 = if let Some(end_str) = params.get("end_id") {
        end_str.parse().unwrap_or(i64::MAX)
    } else {
        let sql = segments::select_max_id();
        match sqlx::query_scalar::<_, i64>(&sql).fetch_one(pool).await {
            Ok(id) => id,
            Err(e) => {
                error!("Failed to query max segment ID: {}", e);
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Database error: {}", e),
                )
                    .into_response();
            }
        }
    };

    // Query segments using duration_samples
    let sql = segments::select_range_for_playlist(start_id, end_id);
    let rows = match sqlx::query(&sql).fetch_all(pool).await {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Query error: {}", e),
            )
                .into_response();
        }
    };

    if rows.is_empty() {
        return no_segments_in_range();
    }

    let mut playlist = String::from("#EXTM3U\n#EXT-X-VERSION:7\n");
    let mut max_duration = 0.0f64;
    let mut segment_list = Vec::new();

    for row in rows {
        let seg_id: i64 = row.get(0);
        let duration_samples: i64 = row.get(1);

        let duration = duration_samples as f64 / sample_rate as f64;
        if duration > max_duration {
            max_duration = duration;
        }

        segment_list.push((seg_id, duration_samples));
    }

    playlist.push_str(&format!("#EXT-X-MEDIA-SEQUENCE:{}\n", start_id));
    playlist.push_str("#EXT-X-PLAYLIST-TYPE:VOD\n");
    playlist.push_str("#EXT-X-INDEPENDENT-SEGMENTS\n");
    playlist.push_str(&format!(
        "#EXT-X-TARGETDURATION:{}\n",
        max_duration.ceil() as u64
    ));
    playlist.push_str("#EXT-X-MAP:URI=\"/api/opus-segment/init.mp4\"\n");

    playlist.push_str(&opus_playlist_entries(
        "/api/opus-segment",
        &segment_list,
        sample_rate,
    ));

    playlist.push_str("#EXT-X-ENDLIST\n");

    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
        playlist,
    )
        .into_response()
}

// Opus fMP4 segment handler for HLS
async fn opus_segment_handler(
    State(state): State<StdArc<AppState>>,
    Path(filename): Path<String>,
    Query(params): Query<OpusSegmentParams>,
    headers: HeaderMap,
) -> impl IntoResponse {
    // Handle init segment request
    if filename == "init.mp4" {
        let timescale = 48000u32;
        let track_id = 1u32;
        let channel_count = 1u16; // Mono
        let sample_rate = 48000u32;

        let init_segment =
            match generate_init_segment(timescale, track_id, channel_count, sample_rate) {
                Ok(data) => data,
                Err(e) => {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("Failed to generate init segment: {}", e),
                    )
                        .into_response();
                }
            };

        return (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, HeaderValue::from_static("audio/mp4")),
                (
                    header::CONTENT_LENGTH,
                    HeaderValue::from_str(&init_segment.len().to_string()).unwrap(),
                ),
            ],
            init_segment,
        )
            .into_response();
    }

    // Parse segment ID from filename (strip .m4s extension)
    let seg_id: i64 = match filename.strip_suffix(".m4s").and_then(|s| s.parse().ok()) {
        Some(id) => id,
        None => {
            return (StatusCode::BAD_REQUEST, "Invalid segment filename").into_response();
        }
    };
    let Some(start_sample) = params.start_sample else {
        return (StatusCode::BAD_REQUEST, "Missing start_sample").into_response();
    };

    let pool = &state.pool;

    let sql = segments::select_audio_by_id(seg_id);
    let audio_data: Vec<u8> = match sqlx::query_scalar(&sql).fetch_optional(pool).await {
        Ok(Some(data)) => data,
        Ok(None) => return (StatusCode::NOT_FOUND, "Segment not found").into_response(),
        Err(e) => {
            error!("Failed to query segment {}: {}", seg_id, e);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Database error: {}", e),
            )
                .into_response();
        }
    };

    // Parse Opus packets
    let opus_packets = match parse_opus_packets(&audio_data) {
        Ok(p) => p,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to parse Opus packets: {}", e),
            )
                .into_response();
        }
    };

    // Generate fMP4 media segment
    let timescale = 48000u32;
    let track_id = 1u32;
    let samples_per_packet = 960u32; // 20ms at 48kHz

    let media_segment = match generate_media_segment(
        seg_id as u32,
        track_id,
        start_sample,
        &opus_packets,
        timescale,
        samples_per_packet,
    ) {
        Ok(data) => data,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to generate media segment: {}", e),
            )
                .into_response();
        }
    };

    let total_len = media_segment.len() as u64;

    // Handle Range requests
    if let Some((start, end)) = requested_range(&headers, total_len) {
        let range_data = media_segment[start as usize..=(end as usize)].to_vec();
        return (
            StatusCode::PARTIAL_CONTENT,
            [
                (header::CONTENT_TYPE, HeaderValue::from_static("audio/mp4")),
                (
                    header::CONTENT_RANGE,
                    HeaderValue::from_str(&format!("bytes {}-{}/{}", start, end, total_len))
                        .unwrap(),
                ),
                (
                    header::CONTENT_LENGTH,
                    HeaderValue::from_str(&(end - start + 1).to_string()).unwrap(),
                ),
            ],
            range_data,
        )
            .into_response();
    }

    // Return full segment
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, HeaderValue::from_static("audio/mp4")),
            (
                header::CONTENT_LENGTH,
                HeaderValue::from_str(&total_len.to_string()).unwrap(),
            ),
        ],
        media_segment,
    )
        .into_response()
}

#[derive(Serialize, ToSchema)]
struct FormatResponse {
    format: String,
}

async fn format_handler(State(state): State<StdArc<AppState>>) -> impl IntoResponse {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::to_string(&FormatResponse {
            format: state.audio_format.clone(),
        })
        .unwrap(),
    )
}

async fn segments_range_handler(State(state): State<StdArc<AppState>>) -> impl IntoResponse {
    let pool = &state.pool;

    let sql = segments::select_min_max_id();
    let result = sqlx::query(&sql).fetch_optional(pool).await;

    match result {
        Ok(Some(row)) => {
            let min_id: Option<i64> = row.get(0);
            let max_id: Option<i64> = row.get(1);
            match (min_id, max_id) {
                (Some(min), Some(max)) => {
                    let range = SegmentRange {
                        start_id: min,
                        end_id: max,
                    };
                    (
                        StatusCode::OK,
                        [(header::CONTENT_TYPE, "application/json")],
                        serde_json::to_string(&range).unwrap(),
                    )
                        .into_response()
                }
                _ => (StatusCode::NOT_FOUND, "No segments found in database").into_response(),
            }
        }
        Ok(None) => (StatusCode::NOT_FOUND, "No segments found in database").into_response(),
        Err(e) => {
            error!("Failed to query segment range: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Database error: {}", e),
            )
                .into_response()
        }
    }
}

async fn metadata_handler(State(state): State<StdArc<AppState>>) -> impl IntoResponse {
    let pool = &state.pool;

    // Helper to fetch metadata value
    async fn get_meta(pool: &SqlitePool, key: &str) -> Result<String, sqlx::Error> {
        let sql = metadata::select_by_key(key);
        sqlx::query_scalar(&sql).fetch_one(pool).await
    }

    // Query all metadata fields
    let unique_id = match get_meta(pool, "unique_id").await {
        Ok(v) => v,
        Err(e) => {
            error!("Failed to query unique_id metadata: {}", e);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                [(header::CONTENT_TYPE, "application/json")],
                serde_json::to_string(
                    &serde_json::json!({"error": format!("Database error: {}", e)}),
                )
                .unwrap(),
            )
                .into_response();
        }
    };

    let name = match get_meta(pool, "name").await {
        Ok(v) => v,
        Err(e) => {
            error!("Failed to query name metadata: {}", e);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                [(header::CONTENT_TYPE, "application/json")],
                serde_json::to_string(
                    &serde_json::json!({"error": format!("Database error: {}", e)}),
                )
                .unwrap(),
            )
                .into_response();
        }
    };

    let audio_format = match get_meta(pool, "audio_format").await {
        Ok(v) => v,
        Err(e) => {
            error!("Failed to query audio_format metadata: {}", e);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                [(header::CONTENT_TYPE, "application/json")],
                serde_json::to_string(
                    &serde_json::json!({"error": format!("Database error: {}", e)}),
                )
                .unwrap(),
            )
                .into_response();
        }
    };

    let bitrate = match get_meta(pool, "bitrate").await {
        Ok(v) => v,
        Err(e) => {
            error!("Failed to query bitrate metadata: {}", e);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                [(header::CONTENT_TYPE, "application/json")],
                serde_json::to_string(
                    &serde_json::json!({"error": format!("Database error: {}", e)}),
                )
                .unwrap(),
            )
                .into_response();
        }
    };

    let sample_rate = match get_meta(pool, "sample_rate").await {
        Ok(v) => v,
        Err(e) => {
            error!("Failed to query sample_rate metadata: {}", e);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                [(header::CONTENT_TYPE, "application/json")],
                serde_json::to_string(
                    &serde_json::json!({"error": format!("Database error: {}", e)}),
                )
                .unwrap(),
            )
                .into_response();
        }
    };

    let version = match get_meta(pool, "version").await {
        Ok(v) => v,
        Err(e) => {
            error!("Failed to query version metadata: {}", e);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                [(header::CONTENT_TYPE, "application/json")],
                serde_json::to_string(
                    &serde_json::json!({"error": format!("Database error: {}", e)}),
                )
                .unwrap(),
            )
                .into_response();
        }
    };

    // Get min/max segment IDs
    let sql = segments::select_min_max_id();
    let (min_id, max_id): (i64, i64) = match sqlx::query(&sql).fetch_one(pool).await {
        Ok(row) => {
            let min: Option<i64> = row.get(0);
            let max: Option<i64> = row.get(1);
            (min.unwrap_or(0), max.unwrap_or(0))
        }
        Err(e) => {
            error!("Failed to query min/max segment IDs: {}", e);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                [(header::CONTENT_TYPE, "application/json")],
                serde_json::to_string(
                    &serde_json::json!({"error": format!("Database error: {}", e)}),
                )
                .unwrap(),
            )
                .into_response();
        }
    };

    let metadata_resp = Metadata {
        unique_id,
        name,
        audio_format,
        bitrate,
        sample_rate,
        version,
        min_id,
        max_id,
    };

    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::to_string(&metadata_resp).unwrap(),
    )
        .into_response()
}

#[derive(serde::Deserialize)]
struct InspectSessionsQueryParams {
    start_ts: Option<i64>,
    end_ts: Option<i64>,
    #[serde(default)]
    sort_desc: bool,
}

async fn sessions_handler(
    State(state): State<StdArc<AppState>>,
    Query(params): Query<InspectSessionsQueryParams>,
) -> impl IntoResponse {
    let pool = &state.pool;

    // Get show name from metadata
    let sql = metadata::select_by_key("name");
    let name: String = match sqlx::query_scalar(&sql).fetch_one(pool).await {
        Ok(n) => n,
        Err(e) => {
            error!("Failed to query name metadata: {}", e);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Database error: {}", e),
            )
                .into_response();
        }
    };

    // Get sample rate for duration calculation
    let sql = metadata::select_by_key("sample_rate");
    let sample_rate: f64 = match sqlx::query_scalar::<_, String>(&sql).fetch_one(pool).await {
        Ok(val) => val.parse().unwrap_or(48000.0),
        Err(_) => 48000.0,
    };

    // Session Boundary Detection using is_timestamp_from_source
    //
    // The is_timestamp_from_source flag (set to 1) marks the first segment of each
    // HTTP connection. Each connection gets its timestamp from the HTTP Date header,
    // creating natural boundaries between recording sessions.
    //
    // This enables accurate detection of which segments are contiguous (from the same
    // connection) vs. which come from different recording attempts after reconnection
    // or schedule breaks.

    // Get all sections with their start id, timestamp, and total duration samples, optionally filtered by date range
    let sql = segments::select_sessions_with_join_filtered(
        params.start_ts,
        params.end_ts,
        params.sort_desc,
    );
    let rows = match sqlx::query(&sql).fetch_all(pool).await {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Query error: {}", e),
            )
                .into_response();
        }
    };

    // (section_id, timestamp_ms, start_segment_id, end_segment_id, total_duration_samples)
    let sessions: Vec<SessionInfo> = rows
        .iter()
        .filter_map(|row| {
            let section_id: i64 = row.get(0);
            let timestamp_ms: i64 = row.get(1);
            let start_segment_id: Option<i64> = row.get(2);
            let end_segment_id: Option<i64> = row.get(3);
            let total_duration_samples: Option<i64> = row.get(4);
            match (start_segment_id, end_segment_id, total_duration_samples) {
                (Some(start_id), Some(end_id), Some(samples)) => {
                    let duration_ms = (samples as f64 / sample_rate * 1000.0) as i64;
                    Some(SessionInfo {
                        section_id,
                        start_id,
                        end_id,
                        timestamp_ms,
                        duration_ms,
                    })
                }
                _ => None,
            }
        })
        .collect();

    let response = SessionsResponse { name, sessions };

    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::to_string(&response).unwrap(),
    )
        .into_response()
}

#[derive(Serialize)]
struct SessionLatestResponse {
    section_id: i64,
    current_end_id: i64,
    segment_count: i64,
}

async fn session_latest_handler(
    State(state): State<StdArc<AppState>>,
    Path(section_id): Path<i64>,
) -> impl IntoResponse {
    let pool = &state.pool;

    // Get the max segment ID and count for this section
    let sql = segments::select_max_and_count_for_section(section_id);
    let result = sqlx::query(&sql).fetch_one(pool).await;

    match result {
        Ok(row) => {
            let max_id: Option<i64> = row.get(0);
            let count: i64 = row.get(1);
            let response = SessionLatestResponse {
                section_id,
                current_end_id: max_id.unwrap_or(0),
                segment_count: count,
            };
            (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "application/json")],
                serde_json::to_string(&response).unwrap(),
            )
                .into_response()
        }
        Err(e) => {
            error!(
                "Failed to query latest segment for section {}: {}",
                section_id, e
            );
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                [(header::CONTENT_TYPE, "application/json")],
                serde_json::to_string(
                    &serde_json::json!({"error": format!("Database error: {}", e)}),
                )
                .unwrap(),
            )
                .into_response()
        }
    }
}

#[derive(serde::Deserialize, IntoParams)]
struct EstimateSegmentParams {
    /// Unix timestamp in milliseconds, within the section
    timestamp_ms: i64,
}

#[derive(Serialize, ToSchema)]
struct EstimateSegmentResponse {
    section_id: i64,
    estimated_segment_id: i64,
    timestamp_ms: i64,
}

#[derive(Serialize, ToSchema)]
struct EstimateSegmentError {
    error: String,
    #[schema(required)]
    section_start_ms: Option<i64>,
    #[schema(required)]
    section_end_ms: Option<i64>,
}

/// Estimate segment ID from timestamp for a given section (inspect mode - SQLite)
async fn estimate_segment_handler(
    State(state): State<StdArc<AppState>>,
    Path(section_id): Path<i64>,
    Query(params): Query<EstimateSegmentParams>,
) -> impl IntoResponse {
    let pool = &state.pool;

    // Get sample rate for duration calculation
    let sql = metadata::select_by_key("sample_rate");
    let sample_rate: f64 = match sqlx::query_scalar::<_, String>(&sql).fetch_one(pool).await {
        Ok(val) => val.parse().unwrap_or(48000.0),
        Err(_) => 48000.0,
    };

    // Get section info with segment bounds and total duration
    let sql = segments::select_section_info_by_id(section_id);
    let row = match sqlx::query(&sql).fetch_optional(pool).await {
        Ok(Some(r)) => r,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                [(header::CONTENT_TYPE, "application/json")],
                serde_json::to_string(&EstimateSegmentError {
                    error: format!("Section {} not found", section_id),
                    section_start_ms: None,
                    section_end_ms: None,
                })
                .unwrap(),
            )
                .into_response();
        }
        Err(e) => {
            error!("Failed to query section info: {}", e);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                [(header::CONTENT_TYPE, "application/json")],
                serde_json::to_string(&EstimateSegmentError {
                    error: format!("Database error: {}", e),
                    section_start_ms: None,
                    section_end_ms: None,
                })
                .unwrap(),
            )
                .into_response();
        }
    };

    let section_start_ms: i64 = row.get(1);
    let start_segment_id: Option<i64> = row.get(2);
    let end_segment_id: Option<i64> = row.get(3);
    let total_duration_samples: Option<i64> = row.get(4);

    // Check if section has any segments
    let (start_id, end_id, total_samples) =
        match (start_segment_id, end_segment_id, total_duration_samples) {
            (Some(s), Some(e), Some(d)) => (s, e, d),
            _ => {
                return (
                    StatusCode::NOT_FOUND,
                    [(header::CONTENT_TYPE, "application/json")],
                    serde_json::to_string(&EstimateSegmentError {
                        error: format!("Section {} has no segments", section_id),
                        section_start_ms: Some(section_start_ms),
                        section_end_ms: None,
                    })
                    .unwrap(),
                )
                    .into_response();
            }
        };

    // Calculate total duration in milliseconds
    let total_duration_ms = (total_samples as f64 / sample_rate * 1000.0) as i64;
    let section_end_ms = section_start_ms + total_duration_ms;

    // Check if timestamp is within bounds
    if params.timestamp_ms < section_start_ms {
        return (
            StatusCode::BAD_REQUEST,
            [(header::CONTENT_TYPE, "application/json")],
            serde_json::to_string(&EstimateSegmentError {
                error: format!(
                    "Timestamp {} is before section start ({})",
                    params.timestamp_ms, section_start_ms
                ),
                section_start_ms: Some(section_start_ms),
                section_end_ms: Some(section_end_ms),
            })
            .unwrap(),
        )
            .into_response();
    }

    if params.timestamp_ms > section_end_ms {
        return (
            StatusCode::BAD_REQUEST,
            [(header::CONTENT_TYPE, "application/json")],
            serde_json::to_string(&EstimateSegmentError {
                error: format!(
                    "Timestamp {} is after section end ({})",
                    params.timestamp_ms, section_end_ms
                ),
                section_start_ms: Some(section_start_ms),
                section_end_ms: Some(section_end_ms),
            })
            .unwrap(),
        )
            .into_response();
    }

    // Calculate estimated segment ID using linear interpolation
    let offset_ms = params.timestamp_ms - section_start_ms;
    let fraction = offset_ms as f64 / total_duration_ms as f64;
    let segment_range = end_id - start_id;
    let estimated_segment_id = start_id + (fraction * segment_range as f64).round() as i64;

    // Clamp to valid range
    let estimated_segment_id = estimated_segment_id.max(start_id).min(end_id);

    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::to_string(&EstimateSegmentResponse {
            section_id,
            estimated_segment_id,
            timestamp_ms: params.timestamp_ms,
        })
        .unwrap(),
    )
        .into_response()
}

async fn inspect_mode_handler() -> impl IntoResponse {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::to_string(&ModeResponse {
            mode: "inspect".to_string(),
        })
        .unwrap(),
    )
}

// Sync handlers moved to serve_record.rs

// ============================================================================
// Receiver Mode - Multi-show frontend with background sync
// ============================================================================

/// State for receiver mode (multi-show with background sync, using PostgreSQL)
pub struct ReceiverAppState {
    pub config: crate::config::SyncConfig,
    pub password: String,
    /// Whether a sync operation is currently in progress (for status/trigger endpoints)
    pub sync_in_progress: std::sync::atomic::AtomicBool,
}

/// Receiver mode: serve frontend with show selection and background sync (PostgreSQL)
pub fn receiver_audio(
    config: crate::config::SyncConfig,
    password: String,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let port = config.port;

    println!("Starting receiver server (PostgreSQL mode)...");
    println!("PostgreSQL URL: {}", config.database.url);
    println!("Remote URL: {}", config.remote_url);
    println!("Sync interval: {} seconds", config.sync_interval_seconds);
    println!("Listening on: http://[::]:{} (IPv4 + IPv6)", port);

    // Clone values for background sync thread
    let sync_config = config.clone();
    let sync_password = password.clone();
    let sync_interval = config.sync_interval_seconds;

    // Create shared state
    let app_state = StdArc::new(ReceiverAppState {
        config: config.clone(),
        password: password.clone(),
        sync_in_progress: std::sync::atomic::AtomicBool::new(false),
    });

    // Spawn background sync thread (lease handling is per-show inside sync_single_show)
    let bg_state = app_state.clone();
    std::thread::spawn(move || {
        loop {
            if bg_state
                .sync_in_progress
                .compare_exchange(
                    false,
                    true,
                    std::sync::atomic::Ordering::SeqCst,
                    std::sync::atomic::Ordering::SeqCst,
                )
                .is_ok()
            {
                println!("[Sync] Starting background sync...");
                match crate::sync::sync_shows(&sync_config, &sync_password) {
                    Ok(crate::sync::SyncResult::Completed) => {
                        println!("[Sync] Background sync completed successfully");
                    }
                    Err(e) => {
                        eprintln!("[Sync] Background sync error: {}", e);
                    }
                }
                bg_state
                    .sync_in_progress
                    .store(false, std::sync::atomic::Ordering::SeqCst);
            } else {
                println!("[Sync] Background sync skipped (sync already in progress)");
            }
            std::thread::sleep(std::time::Duration::from_secs(sync_interval));
        }
    });

    // Create tokio runtime and run server
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async {
        let app = receiver_router(app_state);

        let listener = tokio::net::TcpListener::bind(format!("[::]:{}", port))
            .await
            .map_err(|e| format!("Failed to bind to port {}: {}", port, e))?;
        axum::serve(listener, app)
            .await
            .map_err(|e| format!("Server error: {}", e))?;

        Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
    })
}

/// What the receiver's OpenAPI document says beyond its routes. The version is
/// the package's.
#[derive(OpenApi)]
#[openapi(
    info(
        title = "save_audio_stream receiver API",
        description = "Browse and play back synced shows, and control syncing."
    ),
    tags(
        (name = "server", description = "What this server is"),
        (name = "shows", description = "Synced shows and their recording sessions"),
        (name = "playback", description = "HLS playlists and audio segments"),
        (name = "sync", description = "Syncing from the recording server")
    )
)]
struct ReceiverApiDoc;

// The body of an audio segment in the OpenAPI document, where a bare `Vec<u8>`
// would be a JSON array of numbers. The doc comment below is published there.
/// Audio data
#[derive(ToSchema)]
#[schema(value_type = String, format = Binary)]
struct AudioBytes(#[expect(dead_code, reason = "only describes a body")] Vec<u8>);

/// The receiver's routes, with the OpenAPI document describing them at
/// `/api/openapi.json`. `routes!` takes each path and method from the handler's
/// `#[utoipa::path]`, so a route cannot be served without being documented.
pub fn receiver_router(state: StdArc<ReceiverAppState>) -> Router {
    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(Any);

    let (api_routes, mut openapi) = OpenApiRouter::with_openapi(ReceiverApiDoc::openapi())
        // Show listing and selection
        .routes(routes!(receiver_shows_handler))
        .routes(routes!(receiver_mode_handler))
        // Per-show routes
        .routes(routes!(receiver_show_format_handler))
        .routes(routes!(receiver_show_sessions_handler))
        .routes(routes!(receiver_show_metadata_handler))
        .routes(routes!(receiver_show_segments_range_handler))
        .routes(routes!(receiver_estimate_segment_handler))
        // HLS routes for selected show
        .routes(routes!(receiver_opus_playlist_handler))
        .routes(routes!(receiver_opus_segment_handler))
        .routes(routes!(receiver_aac_playlist_handler))
        .routes(routes!(receiver_aac_segment_handler))
        // Sync control
        .routes(routes!(receiver_trigger_sync_handler))
        .routes(routes!(receiver_sync_status_handler))
        .split_for_parts();
    // utoipa fills this from Cargo.toml, which names no license
    openapi.info.license = None;

    api_routes
        .route("/api/openapi.json", get(async move || Json(openapi)))
        .fallback(crate::web::serve)
        .layer(cors)
        .with_state(state)
}

// ============================================================================
// Receiver Mode Handlers
// ============================================================================

#[derive(Serialize, ToSchema)]
struct ReceiverShowInfo {
    name: String,
    /// Null until the show has been synced, or when its database cannot be read
    #[schema(required)]
    audio_format: Option<String>,
}

#[derive(Serialize, ToSchema)]
struct ReceiverShowsResponse {
    shows: Vec<ReceiverShowInfo>,
}

#[derive(Serialize, ToSchema)]
struct ModeResponse {
    mode: String,
}

/// Server mode
///
/// Always `receiver` here; the other server modes answer with their own name.
#[utoipa::path(
    get,
    path = "/api/mode",
    operation_id = "getMode",
    tag = "server",
    responses(
        (status = 200, description = "The server's mode", body = ModeResponse)
    )
)]
async fn receiver_mode_handler() -> impl IntoResponse {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::to_string(&ModeResponse {
            mode: "receiver".to_string(),
        })
        .unwrap(),
    )
}

/// How many shows are checked at a time, by all listings together. Each takes a
/// connection, and PostgreSQL allows 100 in all by default.
static SHOW_CHECK_SLOTS: Semaphore = Semaphore::const_new(20);

/// The audio format of a show, or None when its database cannot be read
async fn show_audio_format(state: &ReceiverAppState, show_name: &str) -> Option<String> {
    let pool = crate::db_postgres::open_postgres_connection_for_web_request(
        &state.config.database.url,
        &state.password,
        &crate::sync::get_pg_database_name(&state.config.database.prefix, show_name),
    )
    .await
    .ok()?;
    sqlx::query_scalar(&metadata::select_by_key_pg("audio_format"))
        .fetch_one(&pool)
        .await
        .ok()
}

/// List shows
///
/// The configured shows, or every show of the recording server when none are
/// configured (an empty list if it cannot be reached), sorted by name.
#[utoipa::path(
    get,
    path = "/api/shows",
    operation_id = "listShows",
    tag = "shows",
    responses(
        (status = 200, description = "The shows", body = ReceiverShowsResponse)
    )
)]
async fn receiver_shows_handler(
    State(state): State<StdArc<ReceiverAppState>>,
) -> impl IntoResponse {
    // Query PostgreSQL databases for available shows
    // Try to connect to each show database and verify it exists

    // If we have a whitelist, use it. Otherwise query the remote for available shows
    let show_names: Vec<String> = if let Some(ref filter) = state.config.shows {
        filter.iter().map(|s| s.name.clone()).collect()
    } else {
        // Query remote server for available shows (same as sync does)
        let client = reqwest::Client::new();
        let shows_url = format!("{}/api/sync/shows", state.config.remote_url);
        match client.get(&shows_url).send().await {
            Ok(resp) => match resp.json::<serde_json::Value>().await {
                Ok(json) => json
                    .get("shows")
                    .and_then(|s| s.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| {
                                v.get("name").and_then(|n| n.as_str()).map(String::from)
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
                Err(e) => {
                    error!("Failed to parse shows list: {}", e);
                    Vec::new()
                }
            },
            Err(e) => {
                error!("Failed to fetch shows from remote: {}", e);
                Vec::new()
            }
        }
    };

    // Ask every show's database at the same time, so that one that is slow to
    // answer does not hold up the rest
    let mut checks = JoinSet::new();
    for name in show_names {
        let state = state.clone();
        checks.spawn(async move {
            let _slot = SHOW_CHECK_SLOTS.acquire().await.expect("never closed");
            let audio_format = show_audio_format(&state, &name).await;
            ReceiverShowInfo { name, audio_format }
        });
    }
    let mut shows = checks.join_all().await;

    // Sort shows by name
    shows.sort_by(|a, b| a.name.cmp(&b.name));

    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::to_string(&ReceiverShowsResponse { shows }).unwrap(),
    )
        .into_response()
}

/// Open a PostgreSQL connection for a specific show. The error is the answer to
/// give: 404 when the show has no database, 503 when the server cannot be used.
async fn open_show_pg_pool(
    state: &ReceiverAppState,
    show_name: &str,
) -> Result<PgPool, (StatusCode, String)> {
    let database_name = crate::sync::get_pg_database_name(&state.config.database.prefix, show_name);
    crate::db_postgres::open_postgres_connection_for_web_request(
        &state.config.database.url,
        &state.password,
        &database_name,
    )
    .await
    .map_err(|e| {
        error!("Failed to open database for show '{}': {}", show_name, e);
        if crate::db_postgres::is_missing_database(e.as_ref()) {
            (StatusCode::NOT_FOUND, "Show not found".to_string())
        } else {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                format!("Database unavailable: {}", e),
            )
        }
    })
}

/// Audio format of a show
#[utoipa::path(
    get,
    path = "/api/show/{show_name}/format",
    operation_id = "getShowFormat",
    tag = "shows",
    params(
        ("show_name" = String, Path, description = "Show name")
    ),
    responses(
        (status = 200, description = "The audio format", body = FormatResponse),
        (status = 404, description = "Show not found", body = String, content_type = "text/plain"),
        (status = 500, description = "Database error", body = String, content_type = "text/plain"),
        (status = 503, description = "Database unavailable", body = String, content_type = "text/plain")
    )
)]
async fn receiver_show_format_handler(
    State(state): State<StdArc<ReceiverAppState>>,
    Path(show_name): Path<String>,
) -> impl IntoResponse {
    let pool = match open_show_pg_pool(&state, &show_name).await {
        Ok(p) => p,
        Err(e) => return e.into_response(),
    };

    let sql = metadata::select_by_key_pg("audio_format");
    let audio_format: String = match sqlx::query_scalar(&sql).fetch_one(&pool).await {
        Ok(f) => f,
        Err(e) => {
            error!(
                "Failed to query audio_format for show '{}': {}",
                show_name, e
            );
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Database error: {}", e),
            )
                .into_response();
        }
    };

    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::to_string(&FormatResponse {
            format: audio_format,
        })
        .unwrap(),
    )
        .into_response()
}

#[derive(serde::Deserialize, IntoParams)]
struct SessionsQueryParams {
    /// Only sessions starting at or after this Unix timestamp in milliseconds
    #[param(nullable = false)]
    start_ts: Option<i64>,
    /// Only sessions starting before this Unix timestamp in milliseconds
    #[param(nullable = false)]
    end_ts: Option<i64>,
    /// Newest first instead of oldest first
    #[serde(default)]
    sort_desc: bool,
}

/// List recording sessions of a show
#[utoipa::path(
    get,
    path = "/api/show/{show_name}/sessions",
    operation_id = "listShowSessions",
    tag = "shows",
    params(
        ("show_name" = String, Path, description = "Show name"),
        SessionsQueryParams
    ),
    responses(
        (status = 200, description = "The sessions", body = SessionsResponse),
        (status = 400, description = "Invalid query parameter", body = String, content_type = "text/plain"),
        (status = 404, description = "Show not found", body = String, content_type = "text/plain"),
        (status = 500, description = "Database error", body = String, content_type = "text/plain"),
        (status = 503, description = "Database unavailable", body = String, content_type = "text/plain")
    )
)]
async fn receiver_show_sessions_handler(
    State(state): State<StdArc<ReceiverAppState>>,
    Path(show_name): Path<String>,
    Query(params): Query<SessionsQueryParams>,
) -> impl IntoResponse {
    let pool = match open_show_pg_pool(&state, &show_name).await {
        Ok(p) => p,
        Err(e) => return e.into_response(),
    };

    // Get show name from metadata
    let sql = metadata::select_by_key_pg("name");
    let name: String = match sqlx::query_scalar(&sql).fetch_one(&pool).await {
        Ok(n) => n,
        Err(e) => {
            error!("Failed to query name metadata: {}", e);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Database error: {}", e),
            )
                .into_response();
        }
    };

    // Get sample rate for duration calculation
    let sql = metadata::select_by_key_pg("sample_rate");
    let sample_rate: f64 = match sqlx::query_scalar::<_, String>(&sql).fetch_one(&pool).await {
        Ok(val) => val.parse().unwrap_or(48000.0),
        Err(_) => 48000.0,
    };

    // Get all sections with their start id, timestamp, and total duration samples, optionally filtered by date range
    let sql = segments::select_sessions_with_join_pg_filtered(
        params.start_ts,
        params.end_ts,
        params.sort_desc,
    );
    let rows = match sqlx::query(&sql).fetch_all(&pool).await {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Query error: {}", e),
            )
                .into_response();
        }
    };

    // (section_id, timestamp_ms, start_segment_id, end_segment_id, total_duration_samples)
    let sessions: Vec<SessionInfo> = rows
        .iter()
        .filter_map(|row| {
            let section_id: i64 = row.get(0);
            let timestamp_ms: i64 = row.get(1);
            let start_segment_id: Option<i64> = row.get(2);
            let end_segment_id: Option<i64> = row.get(3);
            let total_duration_samples: Option<i64> = row.get(4);
            match (start_segment_id, end_segment_id, total_duration_samples) {
                (Some(start_id), Some(end_id), Some(samples)) => {
                    let duration_ms = (samples as f64 / sample_rate * 1000.0) as i64;
                    Some(SessionInfo {
                        section_id,
                        start_id,
                        end_id,
                        timestamp_ms,
                        duration_ms,
                    })
                }
                _ => None,
            }
        })
        .collect();

    if sessions.is_empty() {
        return (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json")],
            serde_json::to_string(&SessionsResponse {
                name,
                sessions: vec![],
            })
            .unwrap(),
        )
            .into_response();
    }

    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::to_string(&SessionsResponse { name, sessions }).unwrap(),
    )
        .into_response()
}

/// Metadata of a show
#[utoipa::path(
    get,
    path = "/api/show/{show_name}/metadata",
    operation_id = "getShowMetadata",
    tag = "shows",
    params(
        ("show_name" = String, Path, description = "Show name")
    ),
    responses(
        (status = 200, description = "The metadata", body = Metadata),
        (status = 404, description = "Show not found", body = String, content_type = "text/plain"),
        (status = 503, description = "Database unavailable", body = String, content_type = "text/plain")
    )
)]
async fn receiver_show_metadata_handler(
    State(state): State<StdArc<ReceiverAppState>>,
    Path(show_name): Path<String>,
) -> impl IntoResponse {
    let pool = match open_show_pg_pool(&state, &show_name).await {
        Ok(p) => p,
        Err(e) => return e.into_response(),
    };

    // Query all metadata fields using SeaQuery (PostgreSQL)
    let unique_id: String =
        sqlx::query_scalar::<_, String>(&metadata::select_by_key_pg("unique_id"))
            .fetch_optional(&pool)
            .await
            .ok()
            .flatten()
            .unwrap_or_default();
    let name: String = sqlx::query_scalar::<_, String>(&metadata::select_by_key_pg("name"))
        .fetch_optional(&pool)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    let audio_format: String =
        sqlx::query_scalar::<_, String>(&metadata::select_by_key_pg("audio_format"))
            .fetch_optional(&pool)
            .await
            .ok()
            .flatten()
            .unwrap_or_default();
    let bitrate: String = sqlx::query_scalar::<_, String>(&metadata::select_by_key_pg("bitrate"))
        .fetch_optional(&pool)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    let sample_rate: String =
        sqlx::query_scalar::<_, String>(&metadata::select_by_key_pg("sample_rate"))
            .fetch_optional(&pool)
            .await
            .ok()
            .flatten()
            .unwrap_or_default();
    let version: String = sqlx::query_scalar::<_, String>(&metadata::select_by_key_pg("version"))
        .fetch_optional(&pool)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();

    let (min_id, max_id) = sqlx::query(&segments::select_min_max_id_pg())
        .fetch_optional(&pool)
        .await
        .ok()
        .flatten()
        // Both are NULL while the show has no segments
        .and_then(|row| Some((row.get::<Option<i64>, _>(0)?, row.get::<Option<i64>, _>(1)?)))
        .unwrap_or((0, 0));

    let metadata_resp = Metadata {
        unique_id,
        name,
        audio_format,
        bitrate,
        sample_rate,
        version,
        min_id,
        max_id,
    };

    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::to_string(&metadata_resp).unwrap(),
    )
        .into_response()
}

/// First and last segment ID of a show
#[utoipa::path(
    get,
    path = "/api/show/{show_name}/segments/range",
    operation_id = "getShowSegmentRange",
    tag = "shows",
    params(
        ("show_name" = String, Path, description = "Show name")
    ),
    responses(
        (status = 200, description = "The segment IDs", body = SegmentRange),
        (status = 404, description = "Show not found, or no segments found", body = String, content_type = "text/plain"),
        (status = 500, description = "Database error", body = String, content_type = "text/plain"),
        (status = 503, description = "Database unavailable", body = String, content_type = "text/plain")
    )
)]
async fn receiver_show_segments_range_handler(
    State(state): State<StdArc<ReceiverAppState>>,
    Path(show_name): Path<String>,
) -> impl IntoResponse {
    let pool = match open_show_pg_pool(&state, &show_name).await {
        Ok(p) => p,
        Err(e) => return e.into_response(),
    };

    // Both are NULL while the show has no segments
    match sqlx::query_as::<_, (Option<i64>, Option<i64>)>(&segments::select_min_max_id_pg())
        .fetch_one(&pool)
        .await
    {
        Ok((Some(start_id), Some(end_id))) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json")],
            serde_json::to_string(&SegmentRange { start_id, end_id }).unwrap(),
        )
            .into_response(),
        Ok(_) => (StatusCode::NOT_FOUND, "No segments found").into_response(),
        Err(e) => {
            error!(
                "Failed to query segment range for show '{}': {}",
                show_name, e
            );
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Database error: {}", e),
            )
                .into_response()
        }
    }
}

// HLS handlers for receiver mode

#[derive(Deserialize, IntoParams)]
struct ReceiverPlaylistParams {
    /// First segment ID (default: 1)
    #[param(nullable = false)]
    start_id: Option<i64>,
    /// Last segment ID, inclusive (default: the show's last segment)
    #[param(nullable = false)]
    end_id: Option<i64>,
}

/// HLS playlist of a show recorded in Opus
#[utoipa::path(
    get,
    path = "/api/show/{show_name}/opus-playlist.m3u8",
    operation_id = "getShowOpusPlaylist",
    tag = "playback",
    params(
        ("show_name" = String, Path, description = "Show name"),
        ReceiverPlaylistParams
    ),
    responses(
        (status = 200, description = "The HLS playlist, without any segments of the range that do not exist", body = String, content_type = "application/vnd.apple.mpegurl"),
        (status = 400, description = "Invalid query parameter", body = String, content_type = "text/plain"),
        (status = 404, description = "Show not found, or no segments in the range", body = String, content_type = "text/plain"),
        (status = 500, description = "Database error", body = String, content_type = "text/plain"),
        (status = 503, description = "Database unavailable", body = String, content_type = "text/plain")
    )
)]
async fn receiver_opus_playlist_handler(
    State(state): State<StdArc<ReceiverAppState>>,
    Path(show_name): Path<String>,
    Query(params): Query<ReceiverPlaylistParams>,
) -> impl IntoResponse {
    let pool = match open_show_pg_pool(&state, &show_name).await {
        Ok(p) => p,
        Err(e) => return e.into_response(),
    };

    let sample_rate: u32 =
        sqlx::query_scalar::<_, String>(&metadata::select_by_key_pg("sample_rate"))
            .fetch_optional(&pool)
            .await
            .ok()
            .flatten()
            .and_then(|s| s.parse().ok())
            .unwrap_or(48000);

    let start_id = params.start_id.unwrap_or(1);
    let end_id = match params.end_id {
        Some(id) => id,
        None => sqlx::query_scalar::<_, i64>(&segments::select_max_id_pg())
            .fetch_optional(&pool)
            .await
            .ok()
            .flatten()
            .unwrap_or(i64::MAX),
    };

    let segment_rows = match sqlx::query(&segments::select_range_for_playlist_pg(start_id, end_id))
        .fetch_all(&pool)
        .await
    {
        Ok(rows) => rows,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Query error: {}", e),
            )
                .into_response();
        }
    };

    if segment_rows.is_empty() {
        return no_segments_in_range();
    }

    let segment_list: Vec<(i64, i64)> = segment_rows
        .iter()
        .map(|row| (row.get::<i64, _>(0), row.get::<i64, _>(1)))
        .collect();

    let mut playlist = String::from("#EXTM3U\n#EXT-X-VERSION:7\n");
    let max_duration: f64 = segment_list
        .iter()
        .map(|(_, d)| *d as f64 / sample_rate as f64)
        .fold(0.0, f64::max);

    playlist.push_str(&format!("#EXT-X-MEDIA-SEQUENCE:{}\n", start_id));
    playlist.push_str("#EXT-X-PLAYLIST-TYPE:VOD\n");
    playlist.push_str("#EXT-X-INDEPENDENT-SEGMENTS\n");
    playlist.push_str(&format!(
        "#EXT-X-TARGETDURATION:{}\n",
        max_duration.ceil() as u64
    ));
    playlist.push_str(&format!(
        "#EXT-X-MAP:URI=\"/api/show/{}/opus-segment/init.mp4\"\n",
        show_name
    ));

    playlist.push_str(&opus_playlist_entries(
        &format!("/api/show/{show_name}/opus-segment"),
        &segment_list,
        sample_rate,
    ));

    playlist.push_str("#EXT-X-ENDLIST\n");

    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
        playlist,
    )
        .into_response()
}

/// Opus audio segment, as fMP4
///
/// `init.mp4` is the initialization segment, always sent whole.
#[utoipa::path(
    get,
    path = "/api/show/{show_name}/opus-segment/{filename}",
    operation_id = "getShowOpusSegment",
    tag = "playback",
    params(
        ("show_name" = String, Path, description = "Show name"),
        ("filename" = String, Path, description = "`init.mp4`, or `{segment_id}.m4s`", example = "1.m4s"),
        OpusSegmentParams,
        ("Range" = Option<String>, Header, nullable = false, description = "A single byte range, as `bytes=start-end`, `bytes=start-` or `bytes=-length`; one that cannot be satisfied is ignored")
    ),
    responses(
        (status = 200, description = "The whole segment", body = AudioBytes, content_type = "audio/mp4"),
        (
            status = 206,
            description = "The requested byte range",
            body = AudioBytes,
            content_type = "audio/mp4",
            headers(("Content-Range" = String, description = "`bytes start-end/total`"))
        ),
        (status = 400, description = "Invalid segment filename, or missing or invalid `start_sample`", body = String, content_type = "text/plain"),
        (status = 404, description = "Show or segment not found", body = String, content_type = "text/plain"),
        (status = 500, description = "Database error, or unreadable audio", body = String, content_type = "text/plain"),
        (status = 503, description = "Database unavailable", body = String, content_type = "text/plain")
    )
)]
async fn receiver_opus_segment_handler(
    State(state): State<StdArc<ReceiverAppState>>,
    Path((show_name, filename)): Path<(String, String)>,
    Query(params): Query<OpusSegmentParams>,
    headers: HeaderMap,
) -> impl IntoResponse {
    // Handle init segment first (doesn't need database)
    if filename == "init.mp4" {
        let init_segment = match generate_init_segment(48000, 1, 1, 48000) {
            Ok(data) => data,
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Failed to generate init segment: {}", e),
                )
                    .into_response();
            }
        };
        return (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, HeaderValue::from_static("audio/mp4")),
                (
                    header::CONTENT_LENGTH,
                    HeaderValue::from_str(&init_segment.len().to_string()).unwrap(),
                ),
            ],
            init_segment,
        )
            .into_response();
    }

    let seg_id: i64 = match filename.strip_suffix(".m4s").and_then(|s| s.parse().ok()) {
        Some(id) => id,
        None => return (StatusCode::BAD_REQUEST, "Invalid segment filename").into_response(),
    };
    let Some(start_sample) = params.start_sample else {
        return (StatusCode::BAD_REQUEST, "Missing start_sample").into_response();
    };

    let pool = match open_show_pg_pool(&state, &show_name).await {
        Ok(p) => p,
        Err(e) => return e.into_response(),
    };

    let audio_data: Vec<u8> =
        match sqlx::query_scalar::<_, Vec<u8>>(&segments::select_audio_by_id_pg(seg_id))
            .fetch_optional(&pool)
            .await
        {
            Ok(Some(data)) => data,
            Ok(None) => return (StatusCode::NOT_FOUND, "Segment not found").into_response(),
            Err(e) => {
                error!(
                    "Failed to query segment {} for show '{}': {}",
                    seg_id, show_name, e
                );
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Database error: {}", e),
                )
                    .into_response();
            }
        };

    let opus_packets = match parse_opus_packets(&audio_data) {
        Ok(p) => p,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to parse Opus packets: {}", e),
            )
                .into_response();
        }
    };

    let media_segment =
        match generate_media_segment(seg_id as u32, 1, start_sample, &opus_packets, 48000, 960) {
            Ok(data) => data,
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Failed to generate media segment: {}", e),
                )
                    .into_response();
            }
        };

    let total_len = media_segment.len() as u64;

    // Handle Range requests
    if let Some((start, end)) = requested_range(&headers, total_len) {
        let range_data = media_segment[start as usize..=(end as usize)].to_vec();
        return (
            StatusCode::PARTIAL_CONTENT,
            [
                (header::CONTENT_TYPE, HeaderValue::from_static("audio/mp4")),
                (
                    header::CONTENT_RANGE,
                    HeaderValue::from_str(&format!("bytes {}-{}/{}", start, end, total_len))
                        .unwrap(),
                ),
                (
                    header::CONTENT_LENGTH,
                    HeaderValue::from_str(&(end - start + 1).to_string()).unwrap(),
                ),
            ],
            range_data,
        )
            .into_response();
    }

    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, HeaderValue::from_static("audio/mp4")),
            (
                header::CONTENT_LENGTH,
                HeaderValue::from_str(&total_len.to_string()).unwrap(),
            ),
        ],
        media_segment,
    )
        .into_response()
}

/// HLS playlist of a show recorded in AAC
#[utoipa::path(
    get,
    path = "/api/show/{show_name}/playlist.m3u8",
    operation_id = "getShowAacPlaylist",
    tag = "playback",
    params(
        ("show_name" = String, Path, description = "Show name"),
        ReceiverPlaylistParams
    ),
    responses(
        (status = 200, description = "The HLS playlist, without any segments of the range that do not exist", body = String, content_type = "application/vnd.apple.mpegurl"),
        (status = 400, description = "Invalid query parameter", body = String, content_type = "text/plain"),
        (status = 404, description = "Show not found, or no segments in the range", body = String, content_type = "text/plain"),
        (status = 500, description = "Database error", body = String, content_type = "text/plain"),
        (status = 503, description = "Database unavailable", body = String, content_type = "text/plain")
    )
)]
async fn receiver_aac_playlist_handler(
    State(state): State<StdArc<ReceiverAppState>>,
    Path(show_name): Path<String>,
    Query(params): Query<ReceiverPlaylistParams>,
) -> impl IntoResponse {
    let pool = match open_show_pg_pool(&state, &show_name).await {
        Ok(p) => p,
        Err(e) => return e.into_response(),
    };

    let sample_rate: u32 =
        sqlx::query_scalar::<_, String>(&metadata::select_by_key_pg("sample_rate"))
            .fetch_optional(&pool)
            .await
            .ok()
            .flatten()
            .and_then(|s| s.parse().ok())
            .unwrap_or(16000);

    let start_id = params.start_id.unwrap_or(1);
    let end_id = match params.end_id {
        Some(id) => id,
        None => sqlx::query_scalar::<_, i64>(&segments::select_max_id_pg())
            .fetch_optional(&pool)
            .await
            .ok()
            .flatten()
            .unwrap_or(i64::MAX),
    };

    let segment_rows = match sqlx::query(&segments::select_range_for_playlist_pg(start_id, end_id))
        .fetch_all(&pool)
        .await
    {
        Ok(rows) => rows,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Query error: {}", e),
            )
                .into_response();
        }
    };

    if segment_rows.is_empty() {
        return no_segments_in_range();
    }

    let segment_list: Vec<(i64, i64)> = segment_rows
        .iter()
        .map(|row| (row.get::<i64, _>(0), row.get::<i64, _>(1)))
        .collect();

    let mut playlist = String::from("#EXTM3U\n#EXT-X-VERSION:3\n");
    let max_duration: f64 = segment_list
        .iter()
        .map(|(_, d)| *d as f64 / sample_rate as f64)
        .fold(0.0, f64::max);

    playlist.push_str("#EXT-X-PLAYLIST-TYPE:VOD\n");
    playlist.push_str(&format!(
        "#EXT-X-TARGETDURATION:{}\n",
        max_duration.ceil() as u64
    ));

    for (seg_id, duration_samples) in segment_list {
        let duration = duration_samples as f64 / sample_rate as f64;
        playlist.push_str(&format!("#EXTINF:{:.3},\n", duration));
        playlist.push_str(&format!(
            "/api/show/{}/aac-segment/{}.aac\n",
            show_name, seg_id
        ));
    }

    playlist.push_str("#EXT-X-ENDLIST\n");

    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
        playlist,
    )
        .into_response()
}

/// AAC audio segment
#[utoipa::path(
    get,
    path = "/api/show/{show_name}/aac-segment/{filename}",
    operation_id = "getShowAacSegment",
    tag = "playback",
    params(
        ("show_name" = String, Path, description = "Show name"),
        ("filename" = String, Path, description = "`{segment_id}.aac`", example = "1.aac"),
        ("Range" = Option<String>, Header, nullable = false, description = "A single byte range, as `bytes=start-end`, `bytes=start-` or `bytes=-length`; one that cannot be satisfied is ignored")
    ),
    responses(
        (status = 200, description = "The whole segment", body = AudioBytes, content_type = "audio/aac"),
        (
            status = 206,
            description = "The requested byte range",
            body = AudioBytes,
            content_type = "audio/aac",
            headers(("Content-Range" = String, description = "`bytes start-end/total`"))
        ),
        (status = 400, description = "Invalid segment filename", body = String, content_type = "text/plain"),
        (status = 404, description = "Show or segment not found", body = String, content_type = "text/plain"),
        (status = 500, description = "Database error", body = String, content_type = "text/plain"),
        (status = 503, description = "Database unavailable", body = String, content_type = "text/plain")
    )
)]
async fn receiver_aac_segment_handler(
    State(state): State<StdArc<ReceiverAppState>>,
    Path((show_name, filename)): Path<(String, String)>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let seg_id: i64 = match filename.strip_suffix(".aac").and_then(|s| s.parse().ok()) {
        Some(id) => id,
        None => return (StatusCode::BAD_REQUEST, "Invalid segment filename").into_response(),
    };

    let pool = match open_show_pg_pool(&state, &show_name).await {
        Ok(p) => p,
        Err(e) => return e.into_response(),
    };

    let audio_data: Vec<u8> =
        match sqlx::query_scalar::<_, Vec<u8>>(&segments::select_audio_by_id_pg(seg_id))
            .fetch_optional(&pool)
            .await
        {
            Ok(Some(data)) => data,
            Ok(None) => return (StatusCode::NOT_FOUND, "Segment not found").into_response(),
            Err(e) => {
                error!(
                    "Failed to query segment {} for show '{}': {}",
                    seg_id, show_name, e
                );
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Database error: {}", e),
                )
                    .into_response();
            }
        };

    let total_len = audio_data.len() as u64;

    // Handle Range requests
    if let Some((start, end)) = requested_range(&headers, total_len) {
        let range_data = audio_data[start as usize..=(end as usize)].to_vec();
        return (
            StatusCode::PARTIAL_CONTENT,
            [
                (header::CONTENT_TYPE, HeaderValue::from_static("audio/aac")),
                (
                    header::CONTENT_RANGE,
                    HeaderValue::from_str(&format!("bytes {}-{}/{}", start, end, total_len))
                        .unwrap(),
                ),
                (
                    header::CONTENT_LENGTH,
                    HeaderValue::from_str(&(end - start + 1).to_string()).unwrap(),
                ),
            ],
            range_data,
        )
            .into_response();
    }

    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, HeaderValue::from_static("audio/aac")),
            (
                header::CONTENT_LENGTH,
                HeaderValue::from_str(&total_len.to_string()).unwrap(),
            ),
        ],
        audio_data,
    )
        .into_response()
}

// Sync control handlers

#[derive(Serialize, ToSchema)]
struct SyncStatusResponse {
    in_progress: bool,
}

/// Whether a sync is in progress
#[utoipa::path(
    get,
    path = "/api/sync/status",
    operation_id = "getSyncStatus",
    tag = "sync",
    responses(
        (status = 200, description = "The sync status", body = SyncStatusResponse)
    )
)]
async fn receiver_sync_status_handler(
    State(state): State<StdArc<ReceiverAppState>>,
) -> impl IntoResponse {
    let in_progress = state
        .sync_in_progress
        .load(std::sync::atomic::Ordering::SeqCst);

    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::to_string(&SyncStatusResponse { in_progress }).unwrap(),
    )
}

#[derive(Serialize, ToSchema)]
struct SyncTriggerResponse {
    message: String,
    already_in_progress: bool,
}

/// Start a sync now
///
/// Answers at once; the sync runs in the background.
#[utoipa::path(
    post,
    path = "/api/sync",
    operation_id = "triggerSync",
    tag = "sync",
    responses(
        (status = 202, description = "Sync started", body = SyncTriggerResponse),
        (status = 409, description = "A sync is already in progress", body = SyncTriggerResponse)
    )
)]
async fn receiver_trigger_sync_handler(
    State(state): State<StdArc<ReceiverAppState>>,
) -> impl IntoResponse {
    // Atomically check-and-set to prevent double-triggering
    if state
        .sync_in_progress
        .compare_exchange(
            false,
            true,
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::SeqCst,
        )
        .is_err()
    {
        return (
            StatusCode::CONFLICT,
            [(header::CONTENT_TYPE, "application/json")],
            serde_json::to_string(&SyncTriggerResponse {
                message: "Sync already in progress".to_string(),
                already_in_progress: true,
            })
            .unwrap(),
        )
            .into_response();
    }

    // Spawn a new sync in a separate thread (lease handling is per-show)
    let sync_config = state.config.clone();
    let sync_password = state.password.clone();
    let trigger_state = state.clone();

    std::thread::spawn(move || {
        println!("[Sync] Manual sync triggered...");
        match crate::sync::sync_shows(&sync_config, &sync_password) {
            Ok(crate::sync::SyncResult::Completed) => {
                println!("[Sync] Manual sync completed successfully");
            }
            Err(e) => {
                eprintln!("[Sync] Manual sync error: {}", e);
            }
        }
        trigger_state
            .sync_in_progress
            .store(false, std::sync::atomic::Ordering::SeqCst);
    });

    (
        StatusCode::ACCEPTED,
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::to_string(&SyncTriggerResponse {
            message: "Sync started".to_string(),
            already_in_progress: false,
        })
        .unwrap(),
    )
        .into_response()
}

/// Estimate the segment at a timestamp
///
/// Interpolates linearly between the section's first and last segment.
#[utoipa::path(
    get,
    path = "/api/show/{show_name}/session/{section_id}/estimate_segment",
    operation_id = "estimateShowSegment",
    tag = "shows",
    params(
        ("show_name" = String, Path, description = "Show name"),
        ("section_id" = i64, Path, description = "Section ID, as listed by the show's sessions"),
        EstimateSegmentParams
    ),
    responses(
        (status = 200, description = "The estimated segment", body = EstimateSegmentResponse),
        (
            status = 400,
            description = "Timestamp outside the section (JSON), or an invalid parameter (plain text)",
            content(
                (EstimateSegmentError = "application/json"),
                (String = "text/plain")
            )
        ),
        (status = 404, description = "Show or section not found, or the section has no segments", body = EstimateSegmentError),
        (status = 500, description = "Database error", body = EstimateSegmentError),
        (status = 503, description = "Database unavailable", body = EstimateSegmentError)
    )
)]
async fn receiver_estimate_segment_handler(
    State(state): State<StdArc<ReceiverAppState>>,
    Path((show_name, section_id)): Path<(String, i64)>,
    Query(params): Query<EstimateSegmentParams>,
) -> impl IntoResponse {
    let pool = match open_show_pg_pool(&state, &show_name).await {
        Ok(p) => p,
        Err((status, error)) => {
            return (
                status,
                [(header::CONTENT_TYPE, "application/json")],
                serde_json::to_string(&EstimateSegmentError {
                    error,
                    section_start_ms: None,
                    section_end_ms: None,
                })
                .unwrap(),
            )
                .into_response();
        }
    };

    // Get sample rate for duration calculation
    let sql = metadata::select_by_key_pg("sample_rate");
    let sample_rate: f64 = match sqlx::query_scalar::<_, String>(&sql).fetch_one(&pool).await {
        Ok(val) => val.parse().unwrap_or(48000.0),
        Err(_) => 48000.0,
    };

    // Get section info with segment bounds and total duration
    let sql = segments::select_section_info_by_id_pg(section_id);
    let row = match sqlx::query(&sql).fetch_optional(&pool).await {
        Ok(Some(r)) => r,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                [(header::CONTENT_TYPE, "application/json")],
                serde_json::to_string(&EstimateSegmentError {
                    error: format!("Section {} not found", section_id),
                    section_start_ms: None,
                    section_end_ms: None,
                })
                .unwrap(),
            )
                .into_response();
        }
        Err(e) => {
            error!("Failed to query section info: {}", e);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                [(header::CONTENT_TYPE, "application/json")],
                serde_json::to_string(&EstimateSegmentError {
                    error: format!("Database error: {}", e),
                    section_start_ms: None,
                    section_end_ms: None,
                })
                .unwrap(),
            )
                .into_response();
        }
    };

    let section_start_ms: i64 = row.get(1);
    let start_segment_id: Option<i64> = row.get(2);
    let end_segment_id: Option<i64> = row.get(3);
    let total_duration_samples: Option<i64> = row.get(4);

    // Check if section has any segments
    let (start_id, end_id, total_samples) =
        match (start_segment_id, end_segment_id, total_duration_samples) {
            (Some(s), Some(e), Some(d)) => (s, e, d),
            _ => {
                return (
                    StatusCode::NOT_FOUND,
                    [(header::CONTENT_TYPE, "application/json")],
                    serde_json::to_string(&EstimateSegmentError {
                        error: format!("Section {} has no segments", section_id),
                        section_start_ms: Some(section_start_ms),
                        section_end_ms: None,
                    })
                    .unwrap(),
                )
                    .into_response();
            }
        };

    // Calculate total duration in milliseconds
    let total_duration_ms = (total_samples as f64 / sample_rate * 1000.0) as i64;
    let section_end_ms = section_start_ms + total_duration_ms;

    // Check if timestamp is within bounds
    if params.timestamp_ms < section_start_ms {
        return (
            StatusCode::BAD_REQUEST,
            [(header::CONTENT_TYPE, "application/json")],
            serde_json::to_string(&EstimateSegmentError {
                error: format!(
                    "Timestamp {} is before section start ({})",
                    params.timestamp_ms, section_start_ms
                ),
                section_start_ms: Some(section_start_ms),
                section_end_ms: Some(section_end_ms),
            })
            .unwrap(),
        )
            .into_response();
    }

    if params.timestamp_ms > section_end_ms {
        return (
            StatusCode::BAD_REQUEST,
            [(header::CONTENT_TYPE, "application/json")],
            serde_json::to_string(&EstimateSegmentError {
                error: format!(
                    "Timestamp {} is after section end ({})",
                    params.timestamp_ms, section_end_ms
                ),
                section_start_ms: Some(section_start_ms),
                section_end_ms: Some(section_end_ms),
            })
            .unwrap(),
        )
            .into_response();
    }

    // Calculate estimated segment ID using linear interpolation
    let offset_ms = params.timestamp_ms - section_start_ms;
    let fraction = offset_ms as f64 / total_duration_ms as f64;
    let segment_range = end_id - start_id;
    let estimated_segment_id = start_id + (fraction * segment_range as f64).round() as i64;

    // Clamp to valid range
    let estimated_segment_id = estimated_segment_id.max(start_id).min(end_id);

    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::to_string(&EstimateSegmentResponse {
            section_id,
            estimated_segment_id,
            timestamp_ms: params.timestamp_ms,
        })
        .unwrap(),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn range(value: &'static str, total_len: u64) -> Option<(u64, u64)> {
        let headers = HeaderMap::from_iter([(header::RANGE, HeaderValue::from_static(value))]);
        requested_range(&headers, total_len)
    }

    #[test]
    fn a_range_within_the_body_is_honoured() {
        assert_eq!(range("bytes=2-5", 10), Some((2, 5)));
        assert_eq!(range("bytes=2-", 10), Some((2, 9)));
        assert_eq!(range("bytes=2-100", 10), Some((2, 9)));
        assert_eq!(range("bytes=9-9", 10), Some((9, 9)));
    }

    #[test]
    fn a_suffix_range_is_the_end_of_the_body() {
        assert_eq!(range("bytes=-3", 10), Some((7, 9)));
        assert_eq!(range("bytes=-10", 10), Some((0, 9)));
        assert_eq!(range("bytes=-500", 10), Some((0, 9)));
        assert_eq!(range("bytes=-0", 10), None);
        assert_eq!(range("bytes=-3", 0), None);
    }

    #[test]
    fn a_malformed_range_is_ignored() {
        for value in ["bytes=-", "bytes=abc-5", "bytes=2-abc", "bytes=5", "bytes="] {
            assert_eq!(range(value, 10), None, "{value}");
        }
        // Several ranges would need a multipart answer
        assert_eq!(range("bytes=0-1,5-6", 10), None);
    }

    #[test]
    fn a_range_that_cannot_be_satisfied_is_ignored() {
        assert_eq!(range("bytes=5-2", 10), None);
        assert_eq!(range("bytes=10-", 10), None);
        assert_eq!(range("bytes=10-20", 10), None);
        assert_eq!(range("bytes=0-", 0), None);
        assert_eq!(range("bytes=1-2-3", 10), None);
        assert_eq!(range("items=0-5", 10), None);
        assert_eq!(requested_range(&HeaderMap::new(), 10), None);
    }

    /// The statuses of inspect's Opus and AAC endpoints for segment 1.
    async fn inspect_segment_statuses(state: &StdArc<AppState>) -> [StatusCode; 2] {
        let opus = opus_segment_handler(
            State(state.clone()),
            Path("1.m4s".to_string()),
            Query(OpusSegmentParams {
                start_sample: Some(0),
            }),
            HeaderMap::new(),
        )
        .await
        .into_response();
        let aac = aac_segment_handler(
            State(state.clone()),
            Path("1.aac".to_string()),
            HeaderMap::new(),
        )
        .await
        .into_response();
        [opus.status(), aac.status()]
    }

    #[tokio::test]
    async fn inspect_tells_a_missing_segment_from_a_failed_query() {
        let (pool, _guard) = crate::db::create_test_connection_in_temporary_file()
            .await
            .unwrap();
        crate::db::init_database_schema(&pool).await.unwrap();
        let state = StdArc::new(AppState {
            db_path: PathBuf::new(),
            audio_format: "opus".to_string(),
            pool: pool.clone(),
        });

        assert_eq!(
            inspect_segment_statuses(&state).await,
            [StatusCode::NOT_FOUND; 2]
        );

        sqlx::query("DROP TABLE segments")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            inspect_segment_statuses(&state).await,
            [StatusCode::INTERNAL_SERVER_ERROR; 2]
        );
    }

    /// The playlists of a database that holds only these segments, as
    /// `(format, status, body)`.
    async fn inspect_playlists(
        segment_ids: &[i64],
        query: &[(&str, &str)],
    ) -> Vec<(&'static str, StatusCode, String)> {
        let (pool, _guard) = crate::db::create_test_connection_in_temporary_file()
            .await
            .unwrap();
        crate::db::init_database_schema(&pool).await.unwrap();
        crate::db::insert_metadata(&pool, "sample_rate", "48000")
            .await
            .unwrap();
        crate::db::insert_section(&pool, 1, 1000).await.unwrap();
        for &id in segment_ids {
            crate::db::insert_segment_with_id(&pool, id, 1000, 0, b"audio", 1, 480_000)
                .await
                .unwrap();
        }

        let state = State(StdArc::new(AppState {
            db_path: PathBuf::new(),
            audio_format: String::new(),
            pool,
        }));
        let params: HashMap<String, String> = query
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect();
        let opus = opus_hls_playlist_handler(state.clone(), Query(params.clone())).await;
        let aac = hls_playlist_handler(state, Query(params)).await;

        let mut playlists = Vec::new();
        for (format, response) in [("opus", opus.into_response()), ("aac", aac.into_response())] {
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            playlists.push((format, status, String::from_utf8(body.to_vec()).unwrap()));
        }
        playlists
    }

    #[tokio::test]
    async fn an_inspect_playlist_without_segments_is_not_found() {
        let missing_range = [("start_id", "1"), ("end_id", "4")];
        for (format, status, _) in inspect_playlists(&[5, 6], &missing_range).await {
            assert_eq!(status, StatusCode::NOT_FOUND, "{format}");
        }
        for (format, status, _) in inspect_playlists(&[], &[]).await {
            assert_eq!(status, StatusCode::NOT_FOUND, "{format}, empty database");
        }
    }

    #[tokio::test]
    async fn an_inspect_playlist_has_the_segments_that_exist() {
        for (format, status, body) in inspect_playlists(&[5, 6], &[("end_id", "5")]).await {
            assert_eq!(status, StatusCode::OK, "{format}");
            assert_eq!(body.matches("#EXTINF").count(), 1, "{format}: {body}");
            assert!(body.contains("-segment/5."), "{format}: {body}");
        }
    }

    #[test]
    fn opus_playlist_links_start_where_the_previous_segment_ends() {
        // The second session starts after a short segment and ends with another
        let segments = [(7, 480_000), (8, 432_960), (9, 480_000), (10, 48_000)];
        assert_eq!(
            opus_playlist_entries("/seg", &segments, 48_000),
            "#EXTINF:10.000,\n/seg/7.m4s?start_sample=0\n\
             #EXTINF:9.020,\n/seg/8.m4s?start_sample=480000\n\
             #EXTINF:10.000,\n/seg/9.m4s?start_sample=912960\n\
             #EXTINF:1.000,\n/seg/10.m4s?start_sample=1392960\n"
        );
    }

    #[tokio::test]
    async fn an_inspect_opus_segment_starts_where_its_link_says() {
        let (pool, _guard) = crate::db::create_test_connection_in_temporary_file()
            .await
            .unwrap();
        crate::db::init_database_schema(&pool).await.unwrap();
        crate::db::insert_section(&pool, 1, 1000).await.unwrap();
        // One Opus packet of 1 byte
        crate::db::insert_segment_with_id(&pool, 5, 1000, 0, &[1, 0, 7], 1, 960)
            .await
            .unwrap();
        let state = StdArc::new(AppState {
            db_path: PathBuf::new(),
            audio_format: "opus".to_string(),
            pool,
        });

        let segment = async |start_sample| {
            opus_segment_handler(
                State(state.clone()),
                Path("5.m4s".to_string()),
                Query(OpusSegmentParams { start_sample }),
                HeaderMap::new(),
            )
            .await
            .into_response()
        };

        let response = segment(Some(912_960)).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        // The time follows the box's name, version and flags
        let tfdt = body.windows(4).position(|name| name == b"tfdt").unwrap();
        assert_eq!(body[tfdt + 8..tfdt + 16], 912_960u64.to_be_bytes());

        assert_eq!(segment(None).await.status(), StatusCode::BAD_REQUEST);
    }
}
