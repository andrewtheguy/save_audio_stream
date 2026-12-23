import { type RefObject, useEffect, useEffectEvent } from "react";
// Bitmaps, because lock screens do not render SVG artwork. Rendered from artwork.svg.
import artwork256 from "../assets/artwork-256.png?no-inline";
import artwork512 from "../assets/artwork-512.png?no-inline";

const ARTWORK: MediaImage[] = [
  { src: artwork256, sizes: "256x256", type: "image/png" },
  { src: artwork512, sizes: "512x512", type: "image/png" },
];

// Skips used when the OS does not say how far its button moves; the page's buttons match
const SEEK_BACKWARD_S = 15;
const SEEK_FORWARD_S = 30;

// Headsets and car controls often only have next/previous, so those skip within the session
// too, as podcast apps do
const ACTIONS: MediaSessionAction[] = [
  "play",
  "pause",
  "seekbackward",
  "seekforward",
  "seekto",
  "previoustrack",
  "nexttrack",
];

// The OS advances its own clock while playing, so it only needs the position when playback
// starts, stops, recovers from a stall, or jumps.
// Known limitation: the OS clock runs on during a stall, until "playing" corrects it. Only
// reporting "paused" would hold it, and a headset's button would then send play, not pause.
const POSITION_EVENTS = ["play", "playing", "pause", "seeking", "seeked"];

interface MediaSessionOptions {
  audioRef: RefObject<HTMLAudioElement | null>;
  title: string;
  artist: string;
  isPlaying: boolean;
  /** Seconds; anything not finite and positive hides the scrubber. */
  duration: number;
  onPlay: () => void;
  onPause: () => void;
  onSeekBy: (seconds: number) => void;
  onSeekTo: (seconds: number) => void;
}

/**
 * Publishes the player to the OS media controls (lock screen, notification shade, headsets,
 * watches and cars) for as long as the player is mounted.
 */
export function useMediaSession({
  audioRef,
  title,
  artist,
  isPlaying,
  duration,
  onPlay,
  onPause,
  onSeekBy,
  onSeekTo,
}: MediaSessionOptions): void {
  const handleAction = useEffectEvent((details: MediaSessionActionDetails) => {
    switch (details.action) {
      case "play":
        onPlay();
        break;
      case "pause":
        onPause();
        break;
      case "seekbackward":
      case "previoustrack":
        onSeekBy(-(details.seekOffset || SEEK_BACKWARD_S));
        break;
      case "seekforward":
      case "nexttrack":
        onSeekBy(details.seekOffset || SEEK_FORWARD_S);
        break;
      case "seekto":
        if (details.seekTime != null) onSeekTo(details.seekTime);
        break;
    }
  });

  // Registered once, so the controls do not flicker as the player re-renders
  useEffect(() => {
    if (!("mediaSession" in navigator)) return;
    const setHandler = (action: MediaSessionAction, handler: MediaSessionActionHandler | null) => {
      try {
        navigator.mediaSession.setActionHandler(action, handler);
      } catch {
        // The browser does not know this action; it throws rather than ignore it
      }
    };
    for (const action of ACTIONS) setHandler(action, (details) => handleAction(details));
    return () => {
      for (const action of ACTIONS) setHandler(action, null);
      navigator.mediaSession.playbackState = "none";
    };
  }, []);

  useEffect(() => {
    if (!("mediaSession" in navigator)) return;
    navigator.mediaSession.metadata = new MediaMetadata({ title, artist, artwork: ARTWORK });
    return () => {
      navigator.mediaSession.metadata = null;
    };
  }, [title, artist]);

  useEffect(() => {
    if (!("mediaSession" in navigator)) return;
    navigator.mediaSession.playbackState = isPlaying ? "playing" : "paused";
  }, [isPlaying]);

  useEffect(() => {
    const audio = audioRef.current;
    if (!("mediaSession" in navigator) || !audio) return;
    if (!Number.isFinite(duration) || duration <= 0) return;
    const sync = () => {
      navigator.mediaSession.setPositionState({
        duration,
        // A position outside the duration throws
        position: Math.max(0, Math.min(duration, audio.currentTime)),
      });
    };
    sync();
    for (const event of POSITION_EVENTS) audio.addEventListener(event, sync);
    return () => {
      for (const event of POSITION_EVENTS) audio.removeEventListener(event, sync);
      navigator.mediaSession.setPositionState();
    };
  }, [audioRef, duration]);
}
