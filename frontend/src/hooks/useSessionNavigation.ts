import { useEffect, useState } from "react";

interface SessionInfo {
  section_id: number;
  start_id: number;
  end_id: number;
  timestamp_ms: number;
  duration_ms: number;
}

interface UseSessionNavigationProps {
  activeSession: SessionInfo | null;
  sessions: SessionInfo[];
  loading: boolean;
  dateFilter: string;
  pageSize: number;
  setDateFilter: (filter: string) => void;
  setCurrentPage: (page: number) => void;
}

interface UseSessionNavigationResult {
  handleGoToActiveSession: () => void;
}

// Scroll to the active session card
function scrollToActiveSession() {
  requestAnimationFrame(() => {
    const activeCard = document.querySelector(".session-card.active");
    if (activeCard) {
      activeCard.scrollIntoView({ behavior: "smooth", block: "center" });
    }
  });
}

export function useSessionNavigation({
  activeSession,
  sessions,
  loading,
  dateFilter,
  pageSize,
  setDateFilter,
  setCurrentPage,
}: UseSessionNavigationProps): UseSessionNavigationResult {
  const [pendingGoToSession, setPendingGoToSession] = useState<{
    sectionId: number;
    filteredSessions: SessionInfo[];
  } | null>(null);

  // Handle go-to-session after filter is cleared and data is loaded
  useEffect(() => {
    if (pendingGoToSession === null) return;
    if (dateFilter) {
      // Another filter was set before the full list arrived
      setPendingGoToSession(null);
      return;
    }
    // Clearing the filter shows the old filtered list until the full one arrives
    if (loading || sessions === pendingGoToSession.filteredSessions) return;

    const sessionIndex = sessions.findIndex((s) => s.section_id === pendingGoToSession.sectionId);
    if (sessionIndex !== -1) {
      const targetPage = Math.floor(sessionIndex / pageSize) + 1;
      setCurrentPage(targetPage);
      // Scroll after page renders
      setTimeout(scrollToActiveSession, 100);
    }
    setPendingGoToSession(null);
  }, [pendingGoToSession, loading, dateFilter, sessions, pageSize, setCurrentPage]);

  const handleGoToActiveSession = () => {
    if (!activeSession) return;
    if (dateFilter) {
      // Need to clear filter first, then navigate after data loads
      setPendingGoToSession({
        sectionId: activeSession.section_id,
        filteredSessions: sessions,
      });
      setDateFilter("");
    } else {
      // No filter, just find and navigate to the page
      const sessionIndex = sessions.findIndex((s) => s.section_id === activeSession.section_id);
      if (sessionIndex !== -1) {
        const targetPage = Math.floor(sessionIndex / pageSize) + 1;
        setCurrentPage(targetPage);
        // Scroll after page renders
        setTimeout(scrollToActiveSession, 100);
      }
    }
  };

  return {
    handleGoToActiveSession,
  };
}
