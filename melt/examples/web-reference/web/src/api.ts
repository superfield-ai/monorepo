/**
 * The browser's only way to the server. Every path is under /api on the page's own origin. Every response is
 * checked before it reaches a screen. The browser holds no secret: the session is an HttpOnly cookie and the
 * outside service's credential never leaves the server.
 */

export interface SessionInfo {
  user: string;
  role: string;
}

export interface OutsideRecord {
  id: string;
  title: string;
  status: string;
}

// SCOUT(web-reference-server-bound-chord-role) EDIT: replace `role: string` with `ticket: string` to match the new /api/chord body. This interface is the
// type `api.chord` returns; the chordScreen.ts marker covers only its inline parameter type.
export interface ChordConfig {
  /** The Chord server's WebSocket address, from the server's configuration. */
  ws: string;
  session: string;
  actor: string;
  role: string;
}

/** What went wrong, in terms a user can act on. */
export type ApiErrorKind = "signed-out" | "offline" | "server" | "bad-response";

export class ApiError extends Error {
  readonly kind: ApiErrorKind;

  constructor(kind: ApiErrorKind, detail: string, options?: ErrorOptions) {
    super(detail, options);
    this.name = "ApiError";
    this.kind = kind;
  }
}

/** The plain-language copy for each kind of failure. */
export function describe(error: unknown): string {
  if (error instanceof ApiError) {
    switch (error.kind) {
      case "signed-out":
        return "Your session ended. Reload the page to sign in again.";
      case "offline":
        return "The server could not be reached. Check the connection and try again.";
      case "server":
        return "The server could not do that. Try again in a moment.";
      case "bad-response":
        return "The server sent something this page does not understand.";
    }
  }
  return "Something went wrong.";
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

function isSessionInfo(value: unknown): value is SessionInfo {
  return isRecord(value) && typeof value.user === "string" && typeof value.role === "string";
}

function isOutsideRecord(value: unknown): value is OutsideRecord {
  return (
    isRecord(value) &&
    typeof value.id === "string" &&
    typeof value.title === "string" &&
    typeof value.status === "string"
  );
}

// SCOUT(web-reference-server-bound-chord-role) EDIT: this guard requires `typeof value.role === "string"` and rejects the new body (a `ticket`, no `role`)
// as `bad-response`, so the Chord screen would stop booting. Check `ticket` instead.
function isChordConfig(value: unknown): value is ChordConfig {
  return (
    isRecord(value) &&
    typeof value.ws === "string" &&
    typeof value.session === "string" &&
    typeof value.actor === "string" &&
    typeof value.role === "string"
  );
}

async function get<T>(path: string, check: (value: unknown) => value is T, signal?: AbortSignal): Promise<T> {
  let res: Response;
  try {
    res = await fetch(path, { headers: { accept: "application/json" }, signal });
  } catch (error) {
    if (signal?.aborted) throw error;
    throw new ApiError("offline", `GET ${path} could not reach the server`, { cause: error });
  }
  if (res.status === 401) throw new ApiError("signed-out", `GET ${path} needs a session`);
  if (!res.ok) throw new ApiError("server", `GET ${path} failed with status ${res.status}`);
  let body: unknown;
  try {
    body = await res.json();
  } catch (error) {
    throw new ApiError("bad-response", `GET ${path} returned invalid JSON`, { cause: error });
  }
  if (!check(body)) throw new ApiError("bad-response", `GET ${path} returned an unexpected shape`);
  return body;
}

export interface Api {
  session(signal?: AbortSignal): Promise<SessionInfo>;
  record(signal?: AbortSignal): Promise<OutsideRecord>;
  chord(signal?: AbortSignal): Promise<ChordConfig>;
  signOut(): Promise<void>;
}

export const api: Api = {
  session: (signal) => get("/api/session", isSessionInfo, signal),
  record: (signal) => get("/api/record", isOutsideRecord, signal),
  chord: (signal) => get("/api/chord", isChordConfig, signal),
  async signOut() {
    let res: Response;
    try {
      res = await fetch("/api/logout", { method: "POST" });
    } catch (error) {
      throw new ApiError("offline", "POST /api/logout could not reach the server", { cause: error });
    }
    if (!res.ok) throw new ApiError("server", `POST /api/logout failed with status ${res.status}`);
  },
};
