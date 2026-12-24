# Syncing Design Document

**Status**: ✅ Implemented

This document describes the synchronization system that enables the relay architecture. See [README.md](../README.md) for architecture diagram.

## Overview

**Key Design Goals:**
- **Recording server** runs on stable infrastructure with scheduled daily recording windows (required break prevents drift)
- **Receiver pulls data** from recording server via HTTP and stores in PostgreSQL - for live playback, can have intermittent connectivity
- **Resumable transfers** - interrupted syncs resume from last successful segment

**Design Philosophy:**
- **Single responsibility**: Recording server focuses solely on capturing streams and serving sync API. It does not handle exports or long-term storage.
- **Receiver as the hub**: The receiver server is the authoritative source for playback and audio export. All data download/export operations should be performed against the receiver.
- **Temporary vs permanent storage**: SQLite on recording server is temporary (retention-based cleanup). PostgreSQL on receiver is permanent storage.

## Use Case

Record radio streams on a cloud server (stable connection, limited storage), then:
- **Receivers** (home server, NAS) pull recordings to PostgreSQL whenever they're online
- **Export audio** from the receiver for archival, processing, or offline use

## Architecture

### Sender (Recording Server)
- Records audio streams to SQLite databases
- Exposes HTTP API endpoints for listing shows and fetching segments
- Each database has `is_recipient = false` in metadata (allows recording)
- **Temporary storage**: Data is automatically cleaned up based on retention settings

### Receiver (Sync Client)
- Syncs show data from remote sender to local PostgreSQL databases
- Creates PostgreSQL databases named `save_audio_{prefix}_{show_name}` with `is_recipient = true` in metadata (default prefix: `show`)
- Prevents accidental recording to sync target databases
- Requires PostgreSQL server with CREATE DATABASE privileges
- **Permanent storage**: Data persists until manually deleted
- **Export point**: Use receiver APIs or tools to download/export audio

## Receiver Mode

Use the `receiver` command to sync shows from a remote recording server to PostgreSQL. This starts an HTTP server with:
- **Background periodic sync**: Runs automatically at configurable intervals (default: 60 seconds)
- **Web UI**: Browse and play synced audio
- **Manual sync trigger**: Optional button to trigger immediate sync

### Command Syntax

```bash
save_audio_stream receiver --config <CONFIG_FILE>
```

Or for one-time sync without starting the server:
```bash
save_audio_stream receiver --config <CONFIG_FILE> --sync-only
```

### Configuration (TOML)

See [`config/receiver.example.toml`](../config/receiver.example.toml) for a complete example.

### Credentials File

See [`config/user/credentials.example.toml`](../config/user/credentials.example.toml) for the format. Copy to `~/.config/save_audio_stream/credentials.toml`.

### Sync Architecture

**Periodic sync is backend-driven:**
- A background thread runs on the server, triggering sync at `sync_interval_seconds` intervals
- The frontend web UI only displays sync status (polls `/api/sync/status` every 3 seconds)
- The "Sync Now" button provides manual trigger but is not required for operation
- An atomic flag prevents concurrent sync operations

```
┌─────────────────────────────────────────────────────┐
│              Receiver Backend                       │
│  ┌─────────────────────────────────────────────┐   │
│  │  Background Sync Thread (std::thread)       │   │
│  │  - Runs every sync_interval_seconds         │   │
│  │  - Calls sync_shows() automatically         │   │
│  │  - Uses AtomicBool to prevent overlap       │   │
│  └─────────────────────────────────────────────┘   │
│                                                     │
│  ┌─────────────────────────────────────────────┐   │
│  │  HTTP Server (Tokio async)                  │   │
│  │  - GET /api/sync/status → check progress    │   │
│  │  - POST /api/sync → manual trigger          │   │
│  │  - Serves web UI and audio streams          │   │
│  └─────────────────────────────────────────────┘   │
└─────────────────────────────────────────────────────┘
```

### Receiver Configuration Options

| Option | Description | Default |
|--------|-------------|---------|
| `remote_url` | URL of remote recording server | Required |
| `shows` | Show name filter (omit for all) | All shows |
| `port` | HTTP server port | 18000 |
| `sync_interval_seconds` | Seconds between automatic syncs | 60 |
| `chunk_size` | Batch size for segment fetching | 100 |
| `database.url` | PostgreSQL connection URL (without password) | Required |
| `database.credential_profile` | Profile name in credentials.toml `[postgres.<profile>]` | Required |
| `database.prefix` | Prefix in database name (`save_audio_{prefix}_{show}`) | `show` |

## Replace Source

When the recording server is restarted or the source database is replaced (e.g., due to server migration, database corruption, or disk failure), the source's `unique_id` changes. The receiver will refuse to sync because the `source_unique_id` in its metadata no longer matches the new source.

The `replace-source` command allows the receiver to switch to a new source by finding a common point in time where both databases have data, then updating the receiver's tracking metadata to continue syncing from that point.

### Command Syntax

```bash
save_audio_stream replace-source --config <CONFIG_FILE> --show <SHOW_NAME>
```

### How It Works

1. **Query receiver state**: Get the latest section timestamp from the receiver's PostgreSQL database
2. **Query new source**: Call the source's `find_by_timestamp` API with the receiver's timestamp
3. **Validate continuation**: The new source must have a section **after** the receiver's current position
4. **Update metadata**: Atomically update `source_unique_id` and `last_synced_id` to resume from the matched point

### Validation Rules

The replace-source operation enforces strict validation to prevent accidentally replacing with an old or unrelated database:

| Scenario | Result |
|----------|--------|
| Source has section **after** receiver's timestamp | ✅ **Success** - valid continuation |
| Source has only sections **before** receiver's timestamp | ❌ **Error** - source may be old/stale |
| Source is empty (no sections) | ❌ **Error** - cannot verify continuation |
| Receiver is empty (no sections) | ✅ **FreshStart** - will start from beginning |

### Error Messages

**Source is behind receiver:**
```
New source's latest section (ts=1700000000000) is before receiver's current position (ts=1700001000000).
This may indicate an old/stale source database.
```

**Source has no data:**
```
New source has no data. Cannot verify it is a valid continuation.
```

### Result Types

| Result | Description |
|--------|-------------|
| `Replaced` | Successfully found matching point and updated metadata |
| `Skipped` | Another sync/replace operation holds the lease |
| `FreshStart` | Receiver has no existing data, will sync from beginning |

### Example Usage

```bash
# After recording server restart with new database
save_audio_stream replace-source -c receiver.toml --show myradio

# Output on success:
# Source replaced successfully!
#   Old source: db_abc123
#   New source: db_xyz789
#   Matched section: 1700001000000000 (timestamp: 1700001000000)
#   Will resume from segment: 150
#
# Run 'receiver --sync-only' or 'receiver' to continue syncing from new source.
```

### Lease Coordination

Replace-source uses the same lease mechanism as regular sync to prevent concurrent operations. If another sync or replace-source is in progress, the command will be skipped.

## Sync Behavior

Each sync operation (whether periodic or via `--sync-only`):

- **Sequential Processing**: Shows are synced one at a time in the order specified
- **Resumable**: Automatically resumes from last synced segment if interrupted
- **Fail-Fast**: Exits immediately on any network error or metadata mismatch
- **No Retry**: Network errors are not retried - next sync cycle will resume
- **Validation**: Validates metadata compatibility (format, bitrate) on resume
- **Chunked Transfer**: Fetches chunks in batches to handle large datasets efficiently
- **Progress Tracking**: Uses `last_synced_id` metadata instead of `max(id)` for reliable resume

## Database Protection

The `is_recipient` metadata flag prevents database corruption:

```sql
-- Sender databases (allow recording)
INSERT INTO metadata (key, value) VALUES ('is_recipient', 'false');

-- Receiver databases (synced, read-only for recording)
INSERT INTO metadata (key, value) VALUES ('is_recipient', 'true');
```

If you attempt to record to a database with `is_recipient = true`, the application will exit with an error:
```
Cannot record to a recipient database. This database is configured for syncing only.
```

## API Endpoints

> **Note:** For a consolidated API reference covering all modes (Inspect, Receiver, Record), see the [README.md API section](../README.md#available-endpoints).

### Receiver Mode (Playback Server) Endpoints

The receiver exposes these endpoints for web playback and show browsing:

| Endpoint | Description |
|----------|-------------|
| `GET /api/mode` | Returns `{"mode": "receiver"}` |
| `GET /api/shows` | List all synced shows |
| `GET /api/show/{show_name}/format` | Get audio format for a show |
| `GET /api/show/{show_name}/metadata` | Get show metadata (format, bitrate, sample rate, etc.) |
| `GET /api/show/{show_name}/sessions` | List recording sessions for a show |
| `GET /api/show/{show_name}/segments/range` | Get min/max segment IDs for a show |
| `GET /api/show/{show_name}/session/{section_id}/estimate_segment?timestamp_ms=N` | Estimate segment ID from timestamp |
| `GET /api/show/{show_name}/opus-playlist.m3u8` | HLS playlist for Opus shows |
| `GET /api/show/{show_name}/opus-segment/{id}.m4s?start_sample=N` | fMP4 audio segment for Opus, starting at sample N of its playlist |
| `GET /api/show/{show_name}/playlist.m3u8` | HLS playlist for AAC shows |
| `GET /api/show/{show_name}/aac-segment/{id}.aac` | AAC audio segment |
| `GET /api/sync/status` | Check if background sync is in progress |
| `POST /api/sync` | Trigger manual sync |

#### Estimate Segment Endpoint

The estimate segment endpoint calculates which segment corresponds to a given timestamp within a session.

**Request:** `GET /api/show/{show_name}/session/{section_id}/estimate_segment?timestamp_ms=1700000000000`

**Success Response (200):**
```json
{
  "section_id": 1,
  "estimated_segment_id": 150,
  "timestamp_ms": 1700000000000
}
```

**Error Response (400 - timestamp out of bounds):**
```json
{
  "error": "Timestamp 1700000000000 is before section start (1700000100000)",
  "section_start_ms": 1700000100000,
  "section_end_ms": 1700003700000
}
```

**Error Response (404 - section not found):**
```json
{
  "error": "Section 123 not found",
  "section_start_ms": null,
  "section_end_ms": null
}
```

The estimation uses linear interpolation based on total session duration, assuming segments are roughly equal length.

### Sender Mode (Recording Server) Endpoints

The sender (recording server) exposes these endpoints for synchronization:

| Endpoint | Description |
|----------|-------------|
| `GET /api/sync/shows` | List all available shows (databases) |
| `GET /api/sync/shows/:name/metadata` | Get show metadata and segment range |
| `GET /api/sync/shows/:name/sections` | Get sections metadata (id, start_timestamp_ms) |
| `GET /api/sync/shows/:name/segments?start_id=N&end_id=N&limit=N` | Fetch segment batch |

### Metadata Response

```json
{
  "unique_id": "db_a1b2c3d4e5f6",
  "name": "myradio",
  "audio_format": "opus",
  "bitrate": "16",
  "sample_rate": "48000",
  "version": "1",
  "is_recipient": false,
  "min_id": 1,
  "max_id": 1000
}
```

### Segments Response

```json
[
  {
    "id": 1,
    "timestamp_ms": 1700000000000,
    "is_timestamp_from_source": 1,
    "audio_data": "<base64 encoded binary data>",
    "section_id": 1700000000000000
  },
  ...
]
```

## Implementation Details

### Key Components

- **src/sync.rs**: Main sync logic with `sync_shows()` and `sync_single_show()` functions
- **src/db_postgres.rs**: PostgreSQL database management for receiver mode (connection, schema, queries)
- **src/serve.rs**: API endpoints for listing shows, metadata, and segment fetching
- **src/record.rs**: Database protection to reject recording to recipient databases

### Metadata Validation

When resuming a sync, the following metadata fields are validated to ensure compatibility:
- `source_unique_id`: Must match remote `unique_id`
- `audio_format`: Must match (e.g., "opus")
- `bitrate`: Must match (e.g., "16")

### Error Handling

- Network errors cause immediate exit with error message
- Metadata mismatch causes immediate exit with details
- No retry logic - user must re-run the command to resume

### Automatic Cleanup

Recording mode automatically cleans up old sections to prevent unbound database growth:

- **Retention Period**: Configurable per-session via `retention_hours` config option (default: 168 hours / ~1 week)
- **Boundary Preservation**: Always keeps complete sessions by deleting only before natural boundaries (segments with `is_timestamp_from_source = 1`)
- **Timing**: Runs once per day after each recording window completes
- **Safety**: Non-destructive - if cleanup fails, recording continues normally with a warning

**How it works:**
1. Calculates cutoff timestamp (current time - RETENTION_HOURS)
2. Finds the last boundary section before cutoff
3. Deletes all segments with section_id < boundary_section_id
4. Logs the number of segments and sections deleted

This ensures:
- At least ~1 week of data is always retained
- Complete sessions are preserved (no mid-session cuts)
- Disk space is managed automatically on remote servers with limited storage

**For testing:** Set `retention_hours` to smaller values (e.g., 1 or 24) in the session config.
