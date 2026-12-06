import { useEffect, useState } from "react";

/** User preferences, stored per Windows user in WebView local storage. */
export interface Settings {
  /** Reconnect dropped SSH sessions automatically with backoff. */
  autoReconnect: boolean;
  /** Seconds between SSH keepalive packets (5–300). */
  keepaliveSecs: number;
  /** TCP connect timeout in seconds (3–120). */
  timeoutSecs: number;
  /** Parallel SFTP connections per transfer (1–8). */
  transferWorkers: number;
  /** Reopen the previous session tabs (disconnected) on startup. */
  restoreTabs: boolean;
  /** Ask before closing a connected tab. */
  confirmClose: boolean;
}

const defaults: Settings = {
  autoReconnect: true,
  keepaliveSecs: 15,
  timeoutSecs: 10,
  transferWorkers: 4,
  restoreTabs: true,
  confirmClose: false,
};

const KEY = "shelldock.settings";
const listeners = new Set<(value: Settings) => void>();

function clamp(value: unknown, min: number, max: number, fallback: number) {
  const n = Number(value);
  return Number.isFinite(n)
    ? Math.min(max, Math.max(min, Math.round(n)))
    : fallback;
}

function normalize(raw: Partial<Settings>): Settings {
  return {
    autoReconnect:
      typeof raw.autoReconnect === "boolean"
        ? raw.autoReconnect
        : defaults.autoReconnect,
    keepaliveSecs: clamp(raw.keepaliveSecs, 5, 300, defaults.keepaliveSecs),
    timeoutSecs: clamp(raw.timeoutSecs, 3, 120, defaults.timeoutSecs),
    transferWorkers: clamp(raw.transferWorkers, 1, 8, defaults.transferWorkers),
    restoreTabs:
      typeof raw.restoreTabs === "boolean"
        ? raw.restoreTabs
        : defaults.restoreTabs,
    confirmClose:
      typeof raw.confirmClose === "boolean"
        ? raw.confirmClose
        : defaults.confirmClose,
  };
}

export function getSettings(): Settings {
  try {
    return normalize(JSON.parse(localStorage.getItem(KEY) || "{}"));
  } catch {
    return { ...defaults };
  }
}

export function saveSettings(next: Partial<Settings>) {
  const value = normalize({ ...getSettings(), ...next });
  localStorage.setItem(KEY, JSON.stringify(value));
  for (const listener of listeners) listener(value);
  return value;
}

export function useSettings(): Settings {
  const [value, setValue] = useState(getSettings);
  useEffect(() => {
    listeners.add(setValue);
    return () => {
      listeners.delete(setValue);
    };
  }, []);
  return value;
}

/** Network options forwarded to every Rust command that opens a connection. */
export function connectOptions() {
  const s = getSettings();
  return { timeoutSecs: s.timeoutSecs, keepaliveSecs: s.keepaliveSecs };
}
