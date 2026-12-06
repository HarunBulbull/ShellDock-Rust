import { useEffect, useRef, useState } from "react";
import { Channel, invoke } from "@tauri-apps/api/core";
import { Terminal } from "@xterm/xterm";
import { FitAddon } from "@xterm/addon-fit";
import { SearchAddon } from "@xterm/addon-search";
import {
  Search,
  RotateCw,
  ShieldCheck,
  Unplug,
  Eraser,
  Minus,
  Plus,
  X,
  KeyRound,
} from "lucide-react";
import "@xterm/xterm/css/xterm.css";
import type { Connection, TerminalEvent } from "./types";
import { errorText } from "./types";
import { connectOptions, getSettings } from "./settings";
import { clampMenu } from "./menu";

export type ShellState =
  "connecting" | "connected" | "reconnecting" | "disconnected" | "failed";

interface Props {
  connection: Connection;
  active: boolean;
  hasSavedCredential: boolean;
  autoConnect?: boolean;
  initialSecret?: string;
  onCredentialSaved?: (id: string, saved: boolean) => void;
  onSession: (id: string | null) => void;
  onState?: (state: ShellState) => void;
}

/** Backoff for automatic reconnects (seconds). ~5 minutes in total. */
const RECONNECT_DELAYS = [1, 2, 4, 8, 15, 30, 30, 60, 60, 60];

/** Failures that retrying cannot fix without the user. */
const needsUser = (message: string) =>
  message.startsWith("Authentication failed") ||
  message.startsWith("Host key") ||
  message.startsWith("Review and trust");

export default function TerminalPane({
  connection,
  active,
  hasSavedCredential,
  autoConnect = true,
  initialSecret = "",
  onCredentialSaved,
  onSession,
  onState,
}: Props) {
  const container = useRef<HTMLDivElement>(null),
    term = useRef<Terminal | null>(null),
    search = useRef<SearchAddon | null>(null),
    fit = useRef<FitAddon | null>(null);
  const [status, setStatus] = useState("Disconnected"),
    [secret, setSecret] = useState(initialSecret),
    [remember, setRemember] = useState(true),
    [busy, setBusy] = useState(false),
    [query, setQuery] = useState(""),
    [showSearch, setShowSearch] = useState(false),
    [hasHistory, setHasHistory] = useState(false),
    [showPromptCard, setShowPromptCard] = useState(false),
    [fontSize, setFontSize] = useState(
      () => Number(localStorage.getItem("terminal.fontSize")) || 14,
    ),
    [menu, setMenu] = useState<{ x: number; y: number } | null>(null),
    [retry, setRetry] = useState<{
      attempt: number;
      at: number;
    } | null>(null),
    [now, setNow] = useState(Date.now());
  const [challenge, setChallenge] = useState<{
      fingerprint: string;
      previous: string | null;
    } | null>(null),
    [failure, setFailure] = useState("");
  /** Workspace id in Rust. It survives shell drops so SFTP and transfers keep
   *  running; only an explicit disconnect or closing the tab releases it. */
  const session = useRef<string | null>(null),
    shellUp = useRef(false),
    alive = useRef(true),
    callback = useRef(onSession),
    stateCallback = useRef(onState),
    credCallback = useRef(onCredentialSaved),
    generation = useRef(0),
    attemptedAuto = useRef(false),
    manualStop = useRef(false),
    secretRef = useRef(secret),
    rememberRef = useRef(remember),
    historyRef = useRef(hasHistory),
    retryTimer = useRef<number | null>(null),
    retryAttempt = useRef(0),
    startRef = useRef<
      (
        trusted?: boolean,
        secretOverride?: string,
        auto?: boolean,
      ) => Promise<void>
    >(async () => {});
  callback.current = onSession;
  stateCallback.current = onState;
  credCallback.current = onCredentialSaved;
  secretRef.current = secret;
  rememberRef.current = remember;
  historyRef.current = hasHistory;

  function report(state: ShellState) {
    stateCallback.current?.(state);
  }

  function updateFontSize(next: number) {
    const clamped = Math.max(10, Math.min(24, next));
    setFontSize(clamped);
    localStorage.setItem("terminal.fontSize", String(clamped));
    if (term.current) {
      term.current.options.fontSize = clamped;
      fit.current?.fit();
    }
  }

  function copySelection() {
    const text = term.current?.getSelection();
    if (!text) return;
    void navigator.clipboard?.writeText(text).catch(() => {});
    term.current?.clearSelection();
  }

  function pasteFromClipboard() {
    // Paste from the menu would otherwise leave focus on the closed menu,
    // forcing an extra click before typing continues.
    term.current?.focus();
    void navigator.clipboard
      ?.readText()
      .then((text) => {
        if (text) term.current?.paste(text);
      })
      .catch(() => {})
      .finally(() => term.current?.focus());
  }

  /** Fits rows/cols to the visible area once per frame and keeps the remote
   *  PTY in sync, so the prompt never ends up below the visible area. */
  const fitFrame = useRef<number | null>(null);
  function scheduleFit() {
    if (fitFrame.current !== null) return;
    fitFrame.current = requestAnimationFrame(() => {
      fitFrame.current = null;
      if (!container.current?.clientWidth || !container.current.clientHeight)
        return;
      fit.current?.fit();
    });
  }
  function syncPtySize() {
    const terminal = term.current;
    if (!terminal || !session.current || !shellUp.current) return;
    void invoke("terminal_resize", {
      id: session.current,
      cols: terminal.cols,
      rows: terminal.rows,
    }).catch(() => {});
  }

  function clearRetry() {
    if (retryTimer.current !== null) window.clearTimeout(retryTimer.current);
    retryTimer.current = null;
    setRetry(null);
  }

  /** Schedules automatic reconnect attempt `attempt` (1-based). */
  function scheduleReconnect(attempt: number, reason: string) {
    clearRetry();
    if (attempt > RECONNECT_DELAYS.length) {
      retryAttempt.current = 0;
      setStatus("Connection lost");
      setFailure(
        `Automatic reconnect stopped after ${RECONNECT_DELAYS.length} attempts. ${reason}`,
      );
      report("failed");
      return;
    }
    retryAttempt.current = attempt;
    const delay = RECONNECT_DELAYS[attempt - 1] * 1000;
    setRetry({ attempt, at: Date.now() + delay });
    setStatus("Reconnecting");
    report("reconnecting");
    retryTimer.current = window.setTimeout(() => {
      retryTimer.current = null;
      setRetry(null);
      void startRef.current(false, undefined, true);
    }, delay);
  }

  function reconnectNow() {
    if (retryTimer.current === null) return;
    clearRetry();
    void startRef.current(false, undefined, true);
  }

  useEffect(() => {
    if (!retry) return;
    const tick = window.setInterval(() => setNow(Date.now()), 500);
    return () => window.clearInterval(tick);
  }, [retry]);

  // Coming back online (Wi-Fi reconnect, resume from sleep) retries at once.
  useEffect(() => {
    const online = () => reconnectNow();
    window.addEventListener("online", online);
    return () => window.removeEventListener("online", online);
  }, []);

  useEffect(() => {
    alive.current = true;
    let dispose = () => {};
    const frame = requestAnimationFrame(() => {
      const terminal = new Terminal({
        cursorBlink: true,
        fontFamily: "Cascadia Code, Consolas, monospace",
        fontSize,
        lineHeight: 1.25,
        scrollback: 10000,
        theme: {
          background: "#1c1c1e",
          foreground: "#d3d8df",
          cursor: "#71b7ff",
          selectionBackground: "#31567a",
        },
      });
      const fitAddon = new FitAddon(),
        searchAddon = new SearchAddon();
      terminal.loadAddon(fitAddon);
      terminal.loadAddon(searchAddon);
      terminal.open(container.current!);
      fitAddon.fit();
      term.current = terminal;
      fit.current = fitAddon;
      search.current = searchAddon;
      const data = terminal.onData((value) => {
        if (session.current && shellUp.current)
          void invoke("terminal_write", {
            id: session.current,
            data: value,
          }).catch(() => {});
      });
      const resize = terminal.onResize(({ cols, rows }) => {
        if (session.current && shellUp.current)
          void invoke("terminal_resize", {
            id: session.current,
            cols,
            rows,
          }).catch(() => {});
      });
      const observer = new ResizeObserver(() => scheduleFit());
      observer.observe(container.current!);
      // Display scale changes (another monitor, Windows scaling) change the
      // cell size without resizing the container.
      let dpiQuery = matchMedia(`(resolution: ${devicePixelRatio}dppx)`);
      const onDpi = () => {
        dpiQuery.removeEventListener("change", onDpi);
        dpiQuery = matchMedia(`(resolution: ${devicePixelRatio}dppx)`);
        dpiQuery.addEventListener("change", onDpi);
        scheduleFit();
      };
      dpiQuery.addEventListener("change", onDpi);
      window.addEventListener("resize", scheduleFit);
      void document.fonts?.ready.then(() => scheduleFit());
      terminal.attachCustomKeyEventHandler((e) => {
        if (e.type !== "keydown") return true;
        if (e.ctrlKey && !e.shiftKey && e.key.toLowerCase() === "f") {
          setShowSearch(true);
          return false;
        }
        if (e.ctrlKey && e.key.toLowerCase() === "c") {
          if (terminal.hasSelection() || e.shiftKey) {
            copySelection();
            return false;
          }
          return true;
        }
        if (e.ctrlKey && !e.altKey && e.key.toLowerCase() === "v") {
          // Ctrl+V and Ctrl+Shift+V paste, like Windows Terminal. Without
          // this, bash receives ^V (quoted-insert) and waits for another key.
          e.preventDefault();
          pasteFromClipboard();
          return false;
        }
        if (e.ctrlKey && (e.key === "=" || e.key === "+")) {
          updateFontSize((terminal.options.fontSize ?? 14) + 1);
          return false;
        }
        if (e.ctrlKey && e.key === "-") {
          updateFontSize((terminal.options.fontSize ?? 14) - 1);
          return false;
        }
        if (e.ctrlKey && e.key === "0") {
          updateFontSize(14);
          return false;
        }
        return true;
      });
      dispose = () => {
        observer.disconnect();
        dpiQuery.removeEventListener("change", onDpi);
        window.removeEventListener("resize", scheduleFit);
        if (fitFrame.current !== null) cancelAnimationFrame(fitFrame.current);
        data.dispose();
        resize.dispose();
        terminal.dispose();
        term.current = null;
        fit.current = null;
        search.current = null;
      };

      const canAutoStart =
        autoConnect &&
        !manualStop.current &&
        !attemptedAuto.current &&
        (connection.auth === "agent" ||
          connection.auth === "privateKey" ||
          hasSavedCredential ||
          Boolean(initialSecret));
      if (canAutoStart) {
        attemptedAuto.current = true;
        void start(false, initialSecret);
      }
    });
    return () => {
      alive.current = false;
      generation.current++;
      cancelAnimationFrame(frame);
      if (retryTimer.current !== null) window.clearTimeout(retryTimer.current);
      dispose();
      if (session.current) void invoke("disconnect", { id: session.current });
      session.current = null;
      shellUp.current = false;
      callback.current(null);
    };
  }, []);

  useEffect(() => {
    if (active) {
      scheduleFit();
      term.current?.focus();
    }
  }, [active]);

  useEffect(() => {
    if (!menu) return;
    const closeMenu = () => setMenu(null);
    window.addEventListener("pointerdown", closeMenu);
    window.addEventListener("keydown", closeMenu);
    return () => {
      window.removeEventListener("pointerdown", closeMenu);
      window.removeEventListener("keydown", closeMenu);
    };
  }, [menu]);

  useEffect(() => {
    if (!challenge) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        setChallenge(null);
        setStatus("Disconnected");
        report("disconnected");
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [challenge]);

  async function start(trusted = false, secretOverride?: string, auto = false) {
    const attempt = ++generation.current;
    manualStop.current = false;
    if (!auto) {
      clearRetry();
      retryAttempt.current = 0;
    }
    setBusy(true);
    setFailure("");
    setStatus(auto ? "Reconnecting" : "Checking host key…");
    report(auto || historyRef.current ? "reconnecting" : "connecting");
    const current = () => alive.current && attempt === generation.current;
    try {
      if (!trusted) {
        const probe = await invoke<{
          fingerprint: string;
          previous: string | null;
        }>("probe_host", { connection, options: connectOptions() });
        if (!current()) return;
        if (probe.fingerprint !== probe.previous) {
          // Never reconnect silently to a server whose identity changed.
          clearRetry();
          retryAttempt.current = 0;
          setChallenge(probe);
          setStatus("Host verification required");
          report("disconnected");
          return;
        }
      }
      setStatus(auto ? "Reconnecting" : "Connecting…");
      const output = new Channel<TerminalEvent>();
      output.onmessage = (event) => {
        if (!current()) return;
        if (event.kind === "output") {
          if (!historyRef.current) setHasHistory(true);
          term.current?.write(new Uint8Array(event.data));
          return;
        }
        if (event.kind === "error") {
          setFailure(event.data);
          return;
        }
        // closed
        shellUp.current = false;
        const info = event.data;
        if (info.reason === "requested") return;
        if (info.reason === "exit") {
          setStatus("Session ended");
          report("disconnected");
          term.current?.writeln(
            `\r\n\x1b[90m[Remote session ended${
              info.exitStatus ? ` · exit status ${info.exitStatus}` : ""
            }]\x1b[0m`,
          );
          return;
        }
        const reason =
          info.reason === "signal"
            ? `The remote shell was terminated (${info.signal}).`
            : "The connection to the server was lost.";
        term.current?.writeln(`\r\n\x1b[33m[${reason}]\x1b[0m`);
        if (getSettings().autoReconnect && !manualStop.current) {
          scheduleReconnect(1, reason);
        } else {
          setStatus("Connection lost");
          report("failed");
        }
      };
      if (historyRef.current) {
        term.current?.writeln("\r\n\x1b[90m─── Reconnecting ───\x1b[0m");
      }
      const usedSecret = secretOverride ?? secretRef.current;
      const id = await invoke<string>("connect", {
        connection,
        secret: usedSecret,
        remember: rememberRef.current,
        output,
        cols: term.current?.cols ?? 100,
        rows: term.current?.rows ?? 30,
        sessionId: session.current,
        options: connectOptions(),
      });
      if (!current()) {
        // Superseded (tab closed or a newer attempt): release only a session
        // that this attempt created.
        if (id !== session.current) await invoke("disconnect", { id });
        return;
      }
      if (rememberRef.current && usedSecret) {
        credCallback.current?.(connection.id, true);
      }
      shellUp.current = true;
      retryAttempt.current = 0;
      clearRetry();
      // The layout may have changed while connecting (banners, overlays);
      // make the server's PTY match what is actually visible.
      scheduleFit();
      requestAnimationFrame(() => requestAnimationFrame(syncPtySize));
      if (session.current !== id) {
        session.current = id;
        callback.current(id);
      }
      setSecret("");
      setShowPromptCard(false);
      setStatus("Connected");
      report("connected");
      term.current?.focus();
    } catch (e) {
      if (!current()) return;
      const message = errorText(e);
      if (auto && !needsUser(message) && getSettings().autoReconnect) {
        scheduleReconnect(retryAttempt.current + 1, message);
        return;
      }
      clearRetry();
      retryAttempt.current = 0;
      setFailure(message);
      setStatus("Connection failed");
      report("failed");
      if (needsUser(message) && historyRef.current) setShowPromptCard(true);
    } finally {
      if (alive.current && attempt === generation.current) setBusy(false);
    }
  }
  startRef.current = start;

  async function accept() {
    try {
      await invoke("trust_host", {
        connection,
        fingerprint: challenge!.fingerprint,
      });
      setChallenge(null);
      await start(true);
    } catch (e) {
      setFailure(errorText(e));
    }
  }

  async function stop() {
    manualStop.current = true;
    generation.current++;
    clearRetry();
    retryAttempt.current = 0;
    shellUp.current = false;
    const id = session.current;
    session.current = null;
    callback.current(null);
    if (id) await invoke("disconnect", { id }).catch(() => {});
    setStatus("Disconnected");
    report("disconnected");
    setBusy(false);
  }

  const connected = status === "Connected";
  const showFullCard = !connected && !retry && (!hasHistory || showPromptCard);
  const showReconnectBanner =
    !connected && (hasHistory || Boolean(retry)) && !showPromptCard;
  const seconds = retry ? Math.max(0, Math.ceil((retry.at - now) / 1000)) : 0;

  return (
    <section className="terminal-pane">
      <div className="pane-toolbar">
        <span
          className={`status-dot ${connected ? "online" : retry || busy ? "pending" : ""}`}
        />
        <span>{status}</span>
        {hasSavedCredential && connection.auth !== "agent" && (
          <span
            className="cred-badge"
            title="Credential saved in Windows Credential Manager"
          >
            <KeyRound size={11} /> Saved credential
          </span>
        )}
        <span className="spacer" />
        <button
          title="Decrease font size (Ctrl+-)"
          onClick={() => updateFontSize(fontSize - 1)}
        >
          <Minus size={13} />
        </button>
        <span className="small muted">{fontSize}px</span>
        <button
          title="Increase font size (Ctrl++)"
          onClick={() => updateFontSize(fontSize + 1)}
        >
          <Plus size={13} />
        </button>
        <button
          title="Clear terminal buffer"
          onClick={() => {
            term.current?.clear();
          }}
        >
          <Eraser size={14} />
        </button>
        <button
          title="Search terminal (Ctrl+F)"
          onClick={() => setShowSearch(!showSearch)}
        >
          <Search size={15} />
        </button>
        <button
          title="Reconnect (opens a new shell; file transfers keep running)"
          disabled={busy && !retry}
          onClick={() => void start()}
        >
          <RotateCw size={15} />
        </button>
        <button
          title="Disconnect"
          disabled={status === "Disconnected" && !busy && !retry}
          onClick={() => void stop()}
        >
          <Unplug size={15} />
        </button>
      </div>
      {showSearch && (
        <div className="search-bar">
          <input
            aria-label="Search terminal"
            autoFocus
            value={query}
            onChange={(e) => {
              setQuery(e.target.value);
              search.current?.findNext(e.target.value);
            }}
            onKeyDown={(e) => {
              if (e.key === "Enter") search.current?.findNext(query);
              if (e.key === "Escape") setShowSearch(false);
            }}
            placeholder="Find in terminal…"
          />
          <button onClick={() => search.current?.findPrevious(query)}>
            Previous
          </button>
          <button onClick={() => search.current?.findNext(query)}>Next</button>
          <button onClick={() => setShowSearch(false)}>Close</button>
        </div>
      )}
      {showReconnectBanner && (
        <div
          className={`reconnect-banner ${retry ? "pending" : ""}`}
          role="region"
          aria-label="Reconnect"
        >
          <span>
            {retry ? (
              <>
                <strong>Connection lost</strong> · Reconnecting in {seconds}s
                (attempt {retry.attempt} of {RECONNECT_DELAYS.length})
                {failure ? ` · ${failure}` : ""}
              </>
            ) : (
              <>
                <strong>{status}</strong>
                {failure
                  ? ` · ${failure}`
                  : " · Terminal history preserved below"}
              </>
            )}
          </span>
          <span className="spacer" />
          {retry ? (
            <>
              <button
                onClick={() => {
                  clearRetry();
                  retryAttempt.current = 0;
                  setStatus("Disconnected");
                  report("disconnected");
                }}
              >
                Stop retrying
              </button>
              <button className="primary" onClick={reconnectNow}>
                Reconnect now
              </button>
            </>
          ) : (
            <>
              <button onClick={() => setShowPromptCard(true)}>
                Credentials…
              </button>
              <button
                className="primary"
                disabled={busy}
                onClick={() => void start()}
              >
                {busy ? status : "Reconnect"}
              </button>
            </>
          )}
        </div>
      )}
      <div
        className="terminal-host"
        ref={container}
        onContextMenu={(e) => {
          e.preventDefault();
          setMenu({ x: e.clientX, y: e.clientY });
        }}
      />
      {showFullCard && (
        <div className="connect-overlay">
          <form
            className="connect-card"
            onSubmit={(e) => {
              e.preventDefault();
              void start();
            }}
          >
            <div className="round-icon">
              <ShieldCheck size={25} />
            </div>
            <h2>{connection.name}</h2>
            <p className="muted">
              {connection.username}@{connection.host}:{connection.port}
            </p>
            {connection.auth !== "agent" && (
              <>
                <label>
                  {connection.auth === "password"
                    ? "Password"
                    : "Private key passphrase"}
                  <input
                    type="password"
                    autoFocus={!hasSavedCredential && !busy}
                    autoComplete="off"
                    value={secret}
                    onChange={(e) => setSecret(e.target.value)}
                    placeholder={
                      hasSavedCredential
                        ? "Saved credential will be used (or enter new)"
                        : connection.auth === "privateKey"
                          ? "Leave empty if key has no passphrase"
                          : "Enter password"
                    }
                  />
                </label>
                <label className="check">
                  <input
                    type="checkbox"
                    checked={remember}
                    onChange={(e) => setRemember(e.target.checked)}
                  />{" "}
                  Save in Windows Credential Manager
                </label>
              </>
            )}
            <button className="primary" disabled={busy || !!challenge}>
              {busy ? status : "Connect to server"}
            </button>
            {hasHistory && (
              <button
                type="button"
                className="link-btn"
                onClick={() => setShowPromptCard(false)}
              >
                Back to terminal output
              </button>
            )}
            <p className="muted small">
              The server key is checked before credentials are sent.
            </p>
            {failure && (
              <p role="alert" className="error">
                {failure}
              </p>
            )}
          </form>
        </div>
      )}
      {connected && failure && (
        <div className="error terminal-error" role="alert">
          <span>{failure}</span>
          <button title="Dismiss error" onClick={() => setFailure("")}>
            <X size={13} />
          </button>
        </div>
      )}
      {menu && (
        <div
          className="context-menu"
          ref={(el) => clampMenu(el)}
          style={{ left: menu.x, top: menu.y }}
          role="menu"
          onPointerDown={(e) => e.stopPropagation()}
        >
          <button
            role="menuitem"
            disabled={!term.current?.hasSelection()}
            onClick={() => {
              copySelection();
              setMenu(null);
              term.current?.focus();
            }}
          >
            Copy
          </button>
          <button
            role="menuitem"
            onClick={() => {
              pasteFromClipboard();
              setMenu(null);
            }}
          >
            Paste
          </button>
          <button
            role="menuitem"
            onClick={() => {
              term.current?.selectAll();
              setMenu(null);
              term.current?.focus();
            }}
          >
            Select All
          </button>
          <hr />
          <button
            role="menuitem"
            onClick={() => {
              setShowSearch(true);
              setMenu(null);
            }}
          >
            Find in Terminal
          </button>
          <button
            role="menuitem"
            onClick={() => {
              term.current?.clear();
              setMenu(null);
            }}
          >
            Clear Buffer
          </button>
          <hr />
          <button
            role="menuitem"
            onClick={() => {
              updateFontSize(fontSize + 1);
              setMenu(null);
            }}
          >
            Zoom In
          </button>
          <button
            role="menuitem"
            onClick={() => {
              updateFontSize(fontSize - 1);
              setMenu(null);
            }}
          >
            Zoom Out
          </button>
          <button
            role="menuitem"
            onClick={() => {
              updateFontSize(14);
              setMenu(null);
            }}
          >
            Reset Zoom (14px)
          </button>
        </div>
      )}
      {challenge && (
        <div className="modal-backdrop">
          <div
            className="modal narrow"
            role="dialog"
            aria-modal="true"
            aria-labelledby="trust-title"
          >
            <ShieldCheck size={28} />
            <h2 id="trust-title">
              {challenge.previous
                ? "Server identity has changed"
                : "Verify server identity"}
            </h2>
            <p>
              {challenge.previous
                ? "The stored host key differs. This may indicate a reinstalled server or an intercepted connection."
                : "Compare this fingerprint with one obtained from the server administrator through a trusted channel."}
            </p>
            <p className="muted">
              {connection.host}:{connection.port}
            </p>
            <code className="fingerprint">{challenge.fingerprint}</code>
            {challenge.previous && (
              <>
                <p>Previously trusted</p>
                <code className="fingerprint">{challenge.previous}</code>
              </>
            )}
            <div className="actions">
              <button
                onClick={() => {
                  setChallenge(null);
                  setStatus("Disconnected");
                  report("disconnected");
                }}
              >
                Cancel
              </button>
              <button
                className={challenge.previous ? "danger" : "primary"}
                onClick={() => void accept()}
              >
                Trust this key and connect
              </button>
            </div>
          </div>
        </div>
      )}
    </section>
  );
}
