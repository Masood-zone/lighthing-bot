import { apiClient } from "../api/root";

// `queued` is false when the backend did not enqueue the session, e.g. it is
// already queued/running or workers are disabled (MAX_CONCURRENT=0).
export type StartSessionResponse = {
  ok: true;
  queued: boolean;
  id: string;
};

// `wasRunning` is true when a worker process was active. The backend then only
// asks the worker to exit: the session's status stays QUEUED/RUNNING until the
// process is gone, and only then becomes STOPPED.
export type StopSessionResponse = {
  ok: true;
  stopped: true;
  wasRunning: boolean;
};

export async function startSession(
  sessionId: string,
): Promise<StartSessionResponse> {
  const response = await apiClient.post(`/sessions/${sessionId}/start`);
  return response.data as StartSessionResponse;
}

export async function stopSession(
  sessionId: string,
): Promise<StopSessionResponse> {
  const response = await apiClient.post(`/sessions/${sessionId}/stop`);
  return response.data as StopSessionResponse;
}
