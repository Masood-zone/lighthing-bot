import {
  useMutation,
  useQueryClient,
  type QueryClient,
} from "@tanstack/react-query";

import { usersKeys } from "../users/users.keys";
import type { BotStatus, BotUser } from "../users/users.types";
import { startSession, stopSession } from "./session-api";

/** Statuses in which the backend still has the session queued or a worker running. */
export function isActiveStatus(status: BotStatus | string | undefined) {
  return status === "QUEUED" || status === "RUNNING";
}

function patchCachedUser(
  queryClient: QueryClient,
  sessionId: string,
  patch: Partial<Pick<BotUser, "status" | "lastMessage">>,
) {
  queryClient.setQueryData<BotUser[]>(usersKeys.list(), (prev) =>
    prev?.map((u) => (u.id === sessionId ? { ...u, ...patch } : u)),
  );
}

// Session status lives on the user records from GET /users. Both mutations
// cancel any in-flight list fetch first, so a response that left the server
// before the action cannot overwrite the new state. Then they patch the cached
// list and refetch it to pick up the backend's real status.
export const useSessionQueries = () => {
  const queryClient = useQueryClient();

  const resync = () =>
    queryClient.invalidateQueries({ queryKey: usersKeys.list() });
  const cancelListFetch = () =>
    queryClient.cancelQueries({ queryKey: usersKeys.list() });

  const startSessionMutation = useMutation({
    mutationFn: (sessionId: string) => startSession(sessionId),
    onMutate: cancelListFetch,
    onSuccess: (data, sessionId) => {
      if (data.queued) {
        patchCachedUser(queryClient, sessionId, {
          status: "QUEUED",
          lastMessage: "Queued for execution",
        });
      }
    },
    onSettled: resync,
  });

  const stopSessionMutation = useMutation({
    mutationFn: (sessionId: string) => stopSession(sessionId),
    onMutate: cancelListFetch,
    onSuccess: (data, sessionId) => {
      // With no running worker the backend marks the session STOPPED at once.
      // With one, it stays active until the worker exits; the bookings page
      // shows that window as "Stopping".
      if (!data.wasRunning) {
        patchCachedUser(queryClient, sessionId, {
          status: "STOPPED",
          lastMessage: "Stopped",
        });
      }
    },
    onSettled: resync,
  });

  return {
    startSessionMutation,
    stopSessionMutation,
  };
};
