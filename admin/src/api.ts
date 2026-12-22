// Every request carries X-VisalDB: the server refuses /api without it, so that pages of other
// sites cannot use the API through the browser.

export class ApiError extends Error {
  constructor(
    readonly status: number,
    message: string,
  ) {
    super(message);
  }
}

export async function api<T>(path: string, init: RequestInit = {}): Promise<T> {
  const headers = new Headers(init.headers);
  headers.set("X-VisalDB", "1");
  if (init.body !== undefined) {
    headers.set("Content-Type", "application/json");
  }
  const response = await fetch(`/api${path}`, { ...init, headers, credentials: "same-origin" });
  if (!response.ok) {
    let message = response.statusText;
    try {
      const body: { error?: string } = await response.json();
      message = body.error ?? message;
    } catch {
      // Not JSON, such as when the server is not running behind the dev proxy.
    }
    throw new ApiError(response.status, message);
  }
  if (response.status === 204) {
    return undefined as T;
  }
  return response.json() as Promise<T>;
}

export const isUnauthorized = (error: unknown) => error instanceof ApiError && error.status === 401;

export type Me = {
  /** `null` when the server has no users. */
  user: string | null;
  has_users: boolean;
};

export type Database = {
  name: string;
  /** How many PostgreSQL sessions use it now. */
  sessions: number;
};

export const getMe = () => api<Me>("/me");

export const login = (user: string, password: string) =>
  api<{ user: string }>("/login", { method: "POST", body: JSON.stringify({ user, password }) });

export const logout = () => api<void>("/logout", { method: "POST" });

export const getDatabases = () =>
  api<{ databases: Database[] }>("/databases").then((body) => body.databases);
