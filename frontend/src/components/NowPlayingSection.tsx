import { useState } from "react";
import { AudioPlayer } from "./AudioPlayer";
import { HlsUrlModal } from "./HlsUrlModal";
import type { SessionInfo } from "./SessionCard";

interface NowPlayingSectionProps {
  activeSession: SessionInfo | null;
  audioFormat: string;
  dbUniqueId: string;
  getSavedPosition: (sectionId: number) => number | undefined;
  onGoToSession: () => void;
  formatDuration: (seconds: number) => string;
  formatDateWithTimeRange: (startMs: number, endMs: number) => string;
  showName?: string;
  title: string;
}

export function NowPlayingSection({
  activeSession,
  audioFormat,
  dbUniqueId,
  getSavedPosition,
  onGoToSession,
  formatDuration,
  formatDateWithTimeRange,
  showName,
  title,
}: NowPlayingSectionProps) {
  const [showHlsModal, setShowHlsModal] = useState(false);

  if (!activeSession) {
    return (
      <div className="now-playing-section">
        <div className="now-playing-placeholder">Select a session to play</div>
      </div>
    );
  }

  const endTimestampMs = activeSession.timestamp_ms + activeSession.duration_ms;
  const timeRange = formatDateWithTimeRange(activeSession.timestamp_ms, endTimestampMs);

  return (
    <div className="now-playing-section">
      <div className="now-playing-info">
        <span className="now-playing-label">Now Playing:</span>
        <span className="now-playing-time">{timeRange}</span>
        <span className="now-playing-duration">
          Duration: {formatDuration(activeSession.duration_ms / 1000)}
        </span>
        <button
          className="go-to-session-btn"
          onClick={onGoToSession}
          title="Show this session in the list below"
        >
          Go to Session
        </button>
        <button className="show-hls-btn" onClick={() => setShowHlsModal(true)} title="Show HLS URL">
          HLS URL
        </button>
      </div>
      <AudioPlayer
        key={activeSession.section_id}
        format={audioFormat}
        startId={activeSession.start_id}
        endId={activeSession.end_id}
        sessionTimestamp={activeSession.timestamp_ms}
        dbUniqueId={dbUniqueId}
        sectionId={activeSession.section_id}
        initialTime={getSavedPosition(activeSession.section_id)}
        showName={showName}
        title={title}
        subtitle={timeRange}
      />
      {showHlsModal && (
        <HlsUrlModal
          session={activeSession}
          audioFormat={audioFormat}
          showName={showName}
          formatDateWithTimeRange={formatDateWithTimeRange}
          onClose={() => setShowHlsModal(false)}
        />
      )}
    </div>
  );
}
