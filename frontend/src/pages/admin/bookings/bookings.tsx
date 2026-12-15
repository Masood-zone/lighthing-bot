import axios from "axios";
import { useMemo, useState } from "react";
import { toast } from "sonner";

import { Button } from "@/components/ui/button";
import {
  Card,
  CardContent,
  CardDescription,
  CardFooter,
  CardHeader,
  CardTitle,
} from "@/components/ui/card";
import { Badge } from "@/components/ui/badge";
import { Skeleton } from "@/components/ui/skeleton";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";

import { getApiErrorMessage } from "@/services/api/errors";
import {
  isActiveStatus,
  useSessionQueries,
} from "@/services/session/session-queries";
import { useUsersQuery } from "@/services/users/use-users";
import type { BotStatus, BotUser } from "@/services/users/users.types";
import { useBookingSessionStore } from "@/store/booking-session-store";

// Poll quickly while something is queued, running or stopping, slowly otherwise.
const ACTIVE_POLL_MS = 2_000;
const IDLE_POLL_MS = 10_000;
// How long to show "Stopping" while waiting for the worker to exit, before
// falling back to whatever status the backend reports.
const STOPPING_GRACE_MS = 30_000;

type DisplayStatus = BotStatus | "STOPPING";
type BadgeVariant = "default" | "secondary" | "destructive" | "outline";
type StatusMeta = { label: string; variant: BadgeVariant; hint: string };

const STATUS_META: Record<DisplayStatus, StatusMeta> = {
  CREATED: { label: "Not started", variant: "outline", hint: "Never started." },
  QUEUED: {
    label: "Queued",
    variant: "secondary",
    hint: "Waiting for a free worker slot.",
  },
  RUNNING: {
    label: "Running",
    variant: "default",
    hint: "Hunting for an appointment.",
  },
  STOPPING: {
    label: "Stopping…",
    variant: "outline",
    hint: "Stop requested. Waiting for the worker to shut down.",
  },
  STOPPED: {
    label: "Stopped",
    variant: "outline",
    hint: "Stopped. Start it again any time.",
  },
  COMPLETED: {
    label: "Completed",
    variant: "secondary",
    hint: "Finished successfully.",
  },
  ERROR: {
    label: "Error",
    variant: "destructive",
    hint: "The worker exited with an error.",
  },
  BLOCKED: {
    label: "Blocked",
    variant: "destructive",
    hint: "The session cannot run.",
  },
};

function statusMeta(status: DisplayStatus | string): StatusMeta {
  return (
    STATUS_META[status as DisplayStatus] ?? {
      label: String(status || "Unknown"),
      variant: "outline",
      hint: "",
    }
  );
}

function StatusBadge({ status }: { status: DisplayStatus }) {
  const meta = statusMeta(status);
  return <Badge variant={meta.variant}>{meta.label}</Badge>;
}

function formatTime(iso: string | null | undefined) {
  if (!iso) return "—";
  const d = new Date(iso);
  return Number.isNaN(d.getTime()) ? "—" : d.toLocaleString();
}

function userLabel(user: BotUser) {
  return user.config?.email || user.id;
}

function startErrorMessage(error: unknown) {
  if (axios.isAxiosError(error)) {
    const data = error.response?.data as
      | { error?: string; existingSessionId?: string }
      | undefined;
    if (data?.error === "account_session_locked") {
      const other = data.existingSessionId
        ? ` (${data.existingSessionId.slice(0, 8)}…)`
        : "";
      return `This account already has an active session${other}. Stop it first.`;
    }
    if (data?.error === "not_found") return "This user no longer exists.";
  }
  return getApiErrorMessage(error);
}

type PendingAction = "starting" | "stopping";

function BookingsPage() {
  const {
    data: users,
    isPending,
    isError,
    error,
    refetch,
    isFetching,
    dataUpdatedAt,
  } = useUsersQuery({
    refetchInterval: (query) =>
      query.state.data?.some((u) => isActiveStatus(u.status))
        ? ACTIVE_POLL_MS
        : IDLE_POLL_MS,
  });
  const { startSessionMutation, stopSessionMutation } = useSessionQueries();

  const selectedUserId = useBookingSessionStore((s) => s.selectedUserId);
  const setSelectedUserId = useBookingSessionStore((s) => s.setSelectedUserId);
  const trackedIds = useBookingSessionStore((s) => s.trackedIds);
  const track = useBookingSessionStore((s) => s.track);
  const untrack = useBookingSessionStore((s) => s.untrack);
  const stoppingTimers = useBookingSessionStore((s) => s.stoppingTimers);
  const markStopping = useBookingSessionStore((s) => s.markStopping);
  const clearStopping = useBookingSessionStore((s) => s.clearStopping);

  const [pendingById, setPendingById] = useState<
    Record<string, PendingAction | undefined>
  >({});
  const [errorById, setErrorById] = useState<
    Record<string, string | undefined>
  >({});

  // After a stop with a running worker, the backend keeps reporting the session
  // as active until the worker exits. Show that as "Stopping", not as Running
  // with a Stop button.
  const displayStatus = (user: BotUser): DisplayStatus =>
    stoppingTimers[user.id] !== undefined && isActiveStatus(user.status)
      ? "STOPPING"
      : user.status;

  const selectedUser = useMemo(
    () => users?.find((u) => u.id === selectedUserId) ?? null,
    [users, selectedUserId],
  );

  // Cards: sessions started from this page, plus any session the backend
  // reports as active (e.g. started elsewhere). Users deleted on the server
  // drop out automatically.
  const sessions = useMemo(
    () =>
      (users ?? []).filter(
        (u) => trackedIds.includes(u.id) || isActiveStatus(u.status),
      ),
    [users, trackedIds],
  );
  const activeCount = sessions.filter((s) => isActiveStatus(s.status)).length;

  const setPending = (id: string, action: PendingAction | undefined) =>
    setPendingById((m) => ({ ...m, [id]: action }));
  const setError = (id: string, message: string | undefined) =>
    setErrorById((m) => ({ ...m, [id]: message }));

  const startOne = async (user: BotUser) => {
    const sessionId = user.id;
    setPending(sessionId, "starting");
    setError(sessionId, undefined);
    clearStopping(sessionId);
    track(sessionId);

    try {
      const data = await startSessionMutation.mutateAsync(sessionId);
      if (data.queued) {
        toast.success("Session queued", { description: userLabel(user) });
      } else {
        toast.warning("Session was not queued", {
          description:
            "It may already be queued or running, or workers are disabled. Check its status below.",
        });
      }
    } catch (err) {
      const message = startErrorMessage(err);
      setError(sessionId, `Start failed: ${message}`);
      toast.error("Failed to start session", { description: message });
    } finally {
      setPending(sessionId, undefined);
    }
  };

  const stopOne = async (user: BotUser) => {
    const sessionId = user.id;
    setPending(sessionId, "stopping");
    setError(sessionId, undefined);

    try {
      const data = await stopSessionMutation.mutateAsync(sessionId);
      if (data.wasRunning) markStopping(sessionId, STOPPING_GRACE_MS);
      toast.success("Session stopped", { description: userLabel(user) });
    } catch (err) {
      if (axios.isAxiosError(err) && err.response?.status === 404) {
        untrack(sessionId);
        toast.info("Removed deleted user session", {
          description: "This user no longer exists on the server.",
        });
        return;
      }
      const message = getApiErrorMessage(err);
      setError(sessionId, `Stop failed: ${message}`);
      toast.error("Failed to stop session", { description: message });
    } finally {
      setPending(sessionId, undefined);
    }
  };

  const selectedStatus = selectedUser ? displayStatus(selectedUser) : undefined;
  const selectedIsActive =
    selectedStatus !== undefined &&
    (isActiveStatus(selectedStatus) || selectedStatus === "STOPPING");
  const selectedPending = selectedUser ? pendingById[selectedUser.id] : undefined;

  if (isPending) {
    return (
      <div className="flex flex-1 flex-col gap-6" aria-busy="true">
        <PageHeader />
        <Skeleton className="h-40 w-full" />
        <div className="grid gap-4 lg:grid-cols-2">
          <Skeleton className="h-56 w-full" />
          <Skeleton className="h-56 w-full" />
        </div>
      </div>
    );
  }

  if (isError && !users) {
    return (
      <div className="flex flex-1 flex-col gap-6">
        <PageHeader />
        <div className="rounded-md border p-4 text-sm" role="alert">
          <div className="font-medium">Failed to load sessions</div>
          <div className="mt-1 text-muted-foreground">
            {getApiErrorMessage(error)}
          </div>
          <div className="mt-3">
            <Button
              variant="outline"
              className="cursor-pointer"
              onClick={() => refetch()}
              disabled={isFetching}
            >
              {isFetching ? "Retrying…" : "Retry"}
            </Button>
          </div>
        </div>
      </div>
    );
  }

  return (
    <div className="flex flex-1 flex-col gap-6">
      <PageHeader />

      <Card className="overflow-hidden">
        <CardHeader className="border-b">
          <CardTitle className="text-xl">Start a session</CardTitle>
          <CardDescription>
            Select a user, then click “Start booking hunt” to start their
            session.
          </CardDescription>
        </CardHeader>
        <CardContent className="space-y-4">
          {users.length === 0 ? (
            <div className="rounded-md border p-6 text-center">
              <div className="text-sm font-medium">No users found</div>
              <div className="mt-1 text-sm text-muted-foreground">
                Create at least one user before starting sessions.
              </div>
            </div>
          ) : (
            <div className="grid gap-4 md:grid-cols-[1fr_auto] md:items-end">
              <div className="space-y-2">
                <div className="text-sm font-medium" id="bookings-user-label">
                  User
                </div>
                <Select
                  value={selectedUser ? selectedUser.id : ""}
                  onValueChange={(v) => setSelectedUserId(v)}
                >
                  <SelectTrigger
                    className="w-full cursor-pointer"
                    size="default"
                    aria-labelledby="bookings-user-label"
                  >
                    <SelectValue placeholder="Select a user…" />
                  </SelectTrigger>
                  <SelectContent>
                    {users.map((u) => (
                      <SelectItem
                        key={u.id}
                        value={u.id}
                        className="cursor-pointer"
                      >
                        <div className="flex w-full items-center justify-between gap-3">
                          <div className="flex flex-col">
                            <span className="font-medium">
                              {u.config?.displayName || "(No name)"}
                            </span>
                            <span className="text-xs text-muted-foreground">
                              {userLabel(u)}
                            </span>
                          </div>
                          <span className="text-xs text-muted-foreground">
                            {statusMeta(displayStatus(u)).label}
                          </span>
                        </div>
                      </SelectItem>
                    ))}
                  </SelectContent>
                </Select>
              </div>

              <div className="flex gap-2">
                <Button
                  size="lg"
                  className="cursor-pointer"
                  onClick={() => selectedUser && startOne(selectedUser)}
                  disabled={
                    !selectedUser ||
                    selectedIsActive ||
                    selectedPending !== undefined
                  }
                >
                  {selectedPending === "starting"
                    ? "Starting…"
                    : "Start booking hunt"}
                </Button>
              </div>
            </div>
          )}
        </CardContent>
        {selectedUser && selectedStatus ? (
          <CardFooter className="border-t flex-wrap justify-between gap-3">
            <div className="text-sm text-muted-foreground">
              Selected:{" "}
              <span className="font-medium text-foreground">
                {userLabel(selectedUser)}
              </span>
            </div>
            <div className="flex items-center gap-2 text-sm text-muted-foreground">
              {selectedIsActive ? (
                <span>Already active. Stop it below to restart.</span>
              ) : null}
              <StatusBadge status={selectedStatus} />
            </div>
          </CardFooter>
        ) : null}
      </Card>

      <div className="grid gap-4">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <div>
            <h2 className="text-lg font-semibold">Sessions</h2>
            <div className="text-sm text-muted-foreground">
              {activeCount} active · {sessions.length} shown
              {dataUpdatedAt
                ? ` · Updated ${new Date(dataUpdatedAt).toLocaleTimeString()}`
                : ""}
            </div>
          </div>
          <Button
            variant="outline"
            size="sm"
            className="cursor-pointer"
            onClick={() => refetch()}
            disabled={isFetching}
          >
            {isFetching ? "Refreshing…" : "Refresh"}
          </Button>
        </div>

        {isError ? (
          <div
            className="rounded-md border border-destructive/50 p-3 text-sm"
            role="alert"
          >
            <span className="font-medium">
              Couldn’t refresh session status.
            </span>{" "}
            <span className="text-muted-foreground">
              Showing the last known state. {getApiErrorMessage(error)}
            </span>
          </div>
        ) : null}

        {sessions.length === 0 ? (
          <Card>
            <CardHeader>
              <CardTitle className="text-base">No sessions yet</CardTitle>
              <CardDescription>
                Start a booking hunt to create a session card here. Sessions
                running on the server show up here automatically.
              </CardDescription>
            </CardHeader>
          </Card>
        ) : (
          <div className="grid gap-4 lg:grid-cols-2">
            {sessions.map((s) => {
              const status = displayStatus(s);
              const pending = pendingById[s.id];
              const errorMessage = errorById[s.id];

              return (
                <Card key={s.id} className="overflow-hidden">
                  <CardHeader className="border-b">
                    <div className="flex items-start justify-between gap-3">
                      <div className="min-w-0 space-y-1">
                        <CardTitle className="truncate text-lg">
                          {s.config?.displayName || "Booking session"}
                        </CardTitle>
                        <CardDescription className="truncate">
                          {userLabel(s)}
                        </CardDescription>
                      </div>
                      <StatusBadge status={status} />
                    </div>
                  </CardHeader>

                  <CardContent className="space-y-3">
                    <div className="text-sm text-muted-foreground">
                      {status === "STOPPING" || !s.lastMessage
                        ? statusMeta(status).hint
                        : s.lastMessage}
                    </div>
                    <div className="grid gap-2 sm:grid-cols-2">
                      <div>
                        <div className="text-xs text-muted-foreground">
                          Started
                        </div>
                        <div className="text-sm">
                          {formatTime(
                            s.queue?.startedAt || s.queue?.enqueuedAt,
                          )}
                        </div>
                      </div>
                      <div>
                        <div className="text-xs text-muted-foreground">
                          Finished
                        </div>
                        <div className="text-sm">
                          {isActiveStatus(s.status)
                            ? "—"
                            : formatTime(s.queue?.finishedAt)}
                        </div>
                      </div>
                      <div className="sm:col-span-2">
                        <div className="text-xs text-muted-foreground">
                          Session id
                        </div>
                        <div className="truncate font-mono text-sm">{s.id}</div>
                      </div>
                    </div>

                    {errorMessage ? (
                      <div className="text-sm text-destructive" role="alert">
                        {errorMessage}
                      </div>
                    ) : null}
                  </CardContent>

                  <CardFooter className="border-t justify-end gap-2">
                    {isActiveStatus(status) ? (
                      <Button
                        variant="destructive"
                        size="lg"
                        className="cursor-pointer"
                        onClick={() => stopOne(s)}
                        disabled={pending !== undefined}
                      >
                        {pending === "stopping" ? "Stopping…" : "Stop"}
                      </Button>
                    ) : (
                      <>
                        {status !== "STOPPING" ? (
                          <Button
                            variant="ghost"
                            size="lg"
                            className="cursor-pointer"
                            onClick={() => untrack(s.id)}
                            disabled={pending !== undefined}
                          >
                            Dismiss
                          </Button>
                        ) : null}
                        <Button
                          size="lg"
                          className="cursor-pointer"
                          onClick={() => startOne(s)}
                          disabled={
                            pending !== undefined || status === "STOPPING"
                          }
                          title={
                            status === "STOPPING"
                              ? "Available once the worker has shut down"
                              : undefined
                          }
                        >
                          {pending === "starting" ? "Starting…" : "Start"}
                        </Button>
                      </>
                    )}
                  </CardFooter>
                </Card>
              );
            })}
          </div>
        )}
      </div>
    </div>
  );
}

function PageHeader() {
  return (
    <div>
      <h1 className="text-2xl font-semibold">Bookings</h1>
      <p className="text-sm text-muted-foreground">
        Start and manage concurrent booking appointment hunting sessions per
        user.
      </p>
    </div>
  );
}

export default BookingsPage;
