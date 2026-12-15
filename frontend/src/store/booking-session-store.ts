import { create } from "zustand";
import { createJSONStorage, persist } from "zustand/middleware";

// This store only remembers UI choices: the selected user and which sessions
// the admin is tracking on the bookings page. Session status always comes from
// the backend (GET /users), never from here, so it cannot go stale.
type BookingSessionStore = {
  selectedUserId?: string;
  trackedIds: string[];
  // Sessions whose stop succeeded while a worker was still running, mapped to
  // the timer that ends the "Stopping" grace period. Not persisted.
  stoppingTimers: Record<string, number>;
  setSelectedUserId: (selectedUserId?: string) => void;
  track: (sessionId: string) => void;
  untrack: (sessionId: string) => void;
  markStopping: (sessionId: string, graceMs: number) => void;
  clearStopping: (sessionId: string) => void;
};

type PersistedV0 = {
  selectedUserId?: string;
  sessions?: { id: string }[];
};

export const useBookingSessionStore = create<BookingSessionStore>()(
  persist(
    (set, get) => ({
      selectedUserId: undefined,
      trackedIds: [],
      stoppingTimers: {},
      setSelectedUserId: (selectedUserId) => set({ selectedUserId }),
      track: (sessionId) =>
        set((state) =>
          state.trackedIds.includes(sessionId)
            ? state
            : { trackedIds: [...state.trackedIds, sessionId] },
        ),
      untrack: (sessionId) =>
        set((state) => ({
          trackedIds: state.trackedIds.filter((id) => id !== sessionId),
        })),
      markStopping: (sessionId, graceMs) => {
        get().clearStopping(sessionId);
        const timer = window.setTimeout(() => {
          // Only clear if no newer stop replaced this one.
          if (get().stoppingTimers[sessionId] === timer) {
            get().clearStopping(sessionId);
          }
        }, graceMs);
        set((state) => ({
          stoppingTimers: { ...state.stoppingTimers, [sessionId]: timer },
        }));
      },
      clearStopping: (sessionId) => {
        const timer = get().stoppingTimers[sessionId];
        if (timer === undefined) return;
        window.clearTimeout(timer);
        set((state) => {
          const next = { ...state.stoppingTimers };
          delete next[sessionId];
          return { stoppingTimers: next };
        });
      },
    }),
    {
      name: "booking-session-store",
      version: 1,
      storage: createJSONStorage(() => localStorage),
      partialize: (state) => ({
        selectedUserId: state.selectedUserId,
        trackedIds: state.trackedIds,
      }),
      // v0 persisted whole session objects, including a client-side status
      // that could disagree with the backend. Keep only the ids.
      migrate: (persisted, version) => {
        if (version === 0) {
          const old = (persisted ?? {}) as PersistedV0;
          return {
            selectedUserId: old.selectedUserId,
            trackedIds: (old.sessions ?? []).map((s) => s.id),
          };
        }
        return persisted as Pick<
          BookingSessionStore,
          "selectedUserId" | "trackedIds"
        >;
      },
    },
  ),
);
