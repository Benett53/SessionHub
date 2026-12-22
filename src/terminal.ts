// One terminal tab: xterm.js instance + backend connection lifecycle.
import { Channel } from "@tauri-apps/api/core";
import { readText, writeText } from "@tauri-apps/plugin-clipboard-manager";
import { openUrl } from "@tauri-apps/plugin-opener";
import { FitAddon } from "@xterm/addon-fit";
import { SearchAddon } from "@xterm/addon-search";
import { Unicode11Addon } from "@xterm/addon-unicode11";
import { WebLinksAddon } from "@xterm/addon-web-links";
import { WebglAddon } from "@xterm/addon-webgl";
import { Terminal } from "@xterm/xterm";

import { api, errorText, sessionTitle, type ConnEvent, type DeviceInfo, type PromptReply, type Session } from "./api";
import { commandGroups, deviceOf, FAMILIES, type Family } from "./commands";
import { t, tb } from "./i18n";
import { pickKey } from "./keys";
import { notify } from "./notifications";
import { authPrompt, hostKeyPrompt } from "./prompts";
import { state } from "./state";
import { nextTabKey, type Tab, type TabHost, type TabStatus } from "./tab";
import { schemeById } from "./themes";
import { confirmDialog, contextMenu, h, toast, SEP, type MenuItem } from "./ui";
import { pasteLineCount, pasteLines, pasteSafe, remoteLinkTarget } from "./util";

/** Effective terminal colors for a session (session scheme > global > app theme). */
export function schemeFor(session: Session | null) {
  const id = session?.colorScheme || state.settings.terminalScheme || "auto";
  return schemeById(id, isDarkTheme());
}

export const DEFAULT_FONT =
  '"JetBrains Mono", "Cascadia Mono", "Fira Code", "Source Code Pro", "DejaVu Sans Mono", "Ubuntu Mono", "Liberation Mono", Consolas, "Noto Sans Mono", monospace';

export function isDarkTheme() {
  const theme = state.settings.theme;
  if (theme === "system") return window.matchMedia("(prefers-color-scheme: dark)").matches;
  return theme !== "light";
}

export class TerminalTab implements Tab {
  readonly key = nextTabKey();
  readonly kind = "terminal" as const;
  session: Session;
  title: string;
  /** Set when the user renamed the tab; then session edits keep the custom name. */
  customTitle = false;
  status: TabStatus = "connecting";
  statusText = "";
  remoteTitle = "";
  bell = false;
  readonly el: HTMLElement;
  private readonly termEl: HTMLElement;
  private readonly bar: HTMLElement;
  private searchBox: HTMLElement | null = null;
  readonly term: Terminal;
  private readonly fit = new FitAddon();
  private readonly search = new SearchAddon();
  private webgl: WebglAddon | null = null;
  private connId: string | null = null;
  private generation = 0;
  private oneTimePassword: string | null;
  private resizeTimer = 0;
  private lastSize = "";
  private observer: ResizeObserver;
  private reconnectAttempts = 0;
  private reconnectTimer = 0;
  private wasConnected = false;
  private disposed = false;
  /** Result of the automatic device detection (SSH only). */
  detected: DeviceInfo | null = null;
  detecting = false;

  constructor(
    private readonly host: TabHost,
    session: Session,
    password: string | null = null,
  ) {
    this.session = structuredClone(session);
    this.title = sessionTitle(session);
    this.oneTimePassword = password;

    this.termEl = h("div", { class: "term" });
    this.bar = h("div", { class: "term-bar hidden" });
    this.el = h("div", { class: "term-pane" }, this.termEl, this.bar);

    const s = state.settings;
    this.term = new Terminal({
      allowProposedApi: true,
      fontFamily: s.fontFamily.trim() || DEFAULT_FONT,
      fontSize: s.fontSize,
      lineHeight: s.lineHeight,
      cursorStyle: s.cursorStyle,
      cursorBlink: s.cursorBlink,
      scrollback: s.scrollback,
      theme: schemeFor(session).theme,
      macOptionIsMeta: true,
      rightClickSelectsWord: false,
      drawBoldTextInBrightColors: true,
      minimumContrastRatio: 1,
      smoothScrollDuration: 0,
      // OSC 8 hyperlinks. Without this, xterm.js opens them with its own
      // confirm() and window.open().
      linkHandler: {
        activate: (ev, uri) => {
          if (ev.button === 0 && (ev.ctrlKey || ev.metaKey)) void this.openRemoteLink(uri);
        },
      },
    });
    this.el.style.setProperty("--term-bg", String(schemeFor(session).theme.background));
    this.term.loadAddon(this.fit);
    this.term.loadAddon(this.search);
    this.term.loadAddon(new Unicode11Addon());
    this.term.unicode.activeVersion = "11";
    this.term.loadAddon(
      new WebLinksAddon((ev, uri) => {
        if (ev.ctrlKey || ev.metaKey) openUrl(uri).catch(() => undefined);
      }),
    );

    this.term.onData((d) => this.input(d));
    this.term.onBinary((d) => {
      if (this.connId && this.status === "connected") {
        api.writeBinary(this.connId, Array.from(d, (c) => c.charCodeAt(0) & 0xff)).catch(() => undefined);
      }
    });
    this.term.onTitleChange((title) => {
      this.remoteTitle = title;
      this.host.onTabChanged(this);
    });
    this.term.onBell(() => {
      if (!state.settings.bell) return;
      this.el.classList.add("flash");
      setTimeout(() => this.el.classList.remove("flash"), 150);
      if (!this.host.isActive(this)) {
        this.bell = true;
        this.host.onTabChanged(this);
      }
    });
    let selTimer = 0;
    this.term.onSelectionChange(() => {
      if (!state.settings.copyOnSelect) return;
      clearTimeout(selTimer);
      selTimer = window.setTimeout(() => {
        const sel = this.term.getSelection();
        if (sel) writeText(sel).catch(() => undefined);
      }, 150);
    });
    this.term.attachCustomKeyEventHandler((e) => this.keyFilter(e));

    this.termEl.addEventListener("contextmenu", (e) => {
      e.preventDefault();
      if (state.settings.rightClickPaste && !e.shiftKey) {
        this.paste();
      } else {
        this.showMenu(e.clientX, e.clientY);
      }
    });
    // Middle click pastes on Linux, like every X11/Wayland terminal.
    this.termEl.addEventListener("auxclick", (e) => {
      if (e.button === 1 && state.platform === "linux") {
        e.preventDefault();
        this.paste();
      }
    });

    // A paste the webview delivers itself (not through paste() above) takes
    // the same checked path instead of going to xterm.js directly.
    this.termEl.addEventListener(
      "paste",
      (e) => {
        e.preventDefault();
        e.stopPropagation();
        const text = e.clipboardData?.getData("text/plain");
        if (text) void this.pasteText(text);
      },
      true,
    );

    this.observer = new ResizeObserver(() => this.scheduleFit());
  }

  /** Must be called once the element is in the DOM and visible. */
  mount() {
    this.term.open(this.termEl);
    this.applyRenderer();
    this.observer.observe(this.termEl);
    this.fitNow();
    this.connect();
  }

  private applyRenderer() {
    const wanted = state.settings.gpuRendering && state.webgl;
    if (wanted && !this.webgl) {
      try {
        const webgl = new WebglAddon();
        webgl.onContextLoss(() => {
          webgl.dispose();
          this.webgl = null;
        });
        this.term.loadAddon(webgl);
        this.webgl = webgl;
      } catch {
        this.webgl = null; // no WebGL2 -> DOM renderer
      }
    } else if (!wanted && this.webgl) {
      this.webgl.dispose();
      this.webgl = null;
    }
  }

  applySettings() {
    const s = state.settings;
    const o = this.term.options;
    o.fontFamily = s.fontFamily.trim() || DEFAULT_FONT;
    o.fontSize = s.fontSize;
    o.lineHeight = s.lineHeight;
    o.cursorStyle = s.cursorStyle;
    o.cursorBlink = s.cursorBlink;
    o.scrollback = s.scrollback;
    o.theme = schemeFor(this.session).theme;
    this.el.style.setProperty("--term-bg", String(o.theme.background));
    this.applyRenderer();
    this.fitNow();
    // The GPU renderer does not always repaint visible rows on a theme change.
    this.term.refresh(0, this.term.rows - 1);
  }

  // ------------------------------------------------------- connection ----

  async connect() {
    if (this.disposed) return;
    clearTimeout(this.reconnectTimer);
    const gen = ++this.generation;
    this.setStatus("connecting", t("Connecting ..."));
    this.hideBar();

    const onData = new Channel<ArrayBuffer>();
    onData.onmessage = (buf) => {
      if (gen !== this.generation) return;
      this.term.write(buf instanceof ArrayBuffer ? new Uint8Array(buf) : new Uint8Array(buf as unknown as number[]));
    };
    const onEvent = new Channel<ConnEvent>();
    onEvent.onmessage = (ev) => {
      if (gen === this.generation) this.handleEvent(ev);
    };
    const password = this.oneTimePassword;
    this.oneTimePassword = null;
    try {
      const id = await api.connect(this.session, password, this.term.cols, this.term.rows, onData, onEvent);
      if (gen !== this.generation || this.disposed) {
        api.disconnect(id);
        return;
      }
      this.connId = id;
    } catch (e) {
      this.closed(tb(errorText(e)), true);
    }
  }

  private async handleEvent(ev: ConnEvent) {
    switch (ev.type) {
      case "status":
        this.statusText = tb(ev.message);
        this.term.write(`\x1b[2m${this.statusText}\x1b[0m\r\n`);
        this.host.onTabChanged(this);
        break;
      case "notice":
        // Server banners are shown verbatim; only our own notices are translated.
        this.term.write(`\x1b[2m${tb(ev.message).replace(/\r?\n/g, "\r\n")}\x1b[0m\r\n`);
        break;
      case "connected":
        notify("success", t("Connected"), this.title);
        this.wasConnected = true;
        this.reconnectAttempts = 0;
        this.setStatus("connected", t("Connected"));
        this.fitNow(true);
        if (this.host.isActive(this)) this.focus();
        if (this.session.protocol === "ssh" && state.settings.detectDevice && !this.session.deviceType) void this.detect();
        break;
      case "hostKey": {
        const reply = await hostKeyPrompt(ev, this.title);
        this.reply(reply);
        break;
      }
      case "auth": {
        const reply = await authPrompt(ev, this.title);
        this.reply(reply);
        break;
      }
      case "passwordSaved": {
        notify("success", t("Password saved in the system keyring"), this.title, { toast: true });
        const stored = state.session(this.session.id);
        if (stored && !stored.savePassword) {
          try {
            await api.saveSession({ ...stored, savePassword: true }, null);
            await state.reloadStore();
          } catch (e) {
            toast(errorText(e), "error");
          }
        }
        break;
      }
      case "closed":
        this.closed(tb(ev.reason), ev.error);
        break;
    }
  }

  /** Identify the remote system on a separate channel (the shell is not touched). */
  private async detect() {
    const id = this.connId;
    if (!id) return;
    this.detecting = true;
    try {
      const info = await api.detectDevice(id);
      if (id === this.connId) this.detected = info.family === "unknown" ? null : info;
    } catch {
      // detection is best effort
    } finally {
      this.detecting = false;
      this.host.onTabChanged(this);
    }
  }

  /** Device used for ready-made commands: manual choice first, then detection. */
  device(): DeviceInfo | null {
    const manual = this.session.deviceType as Family;
    if (manual && FAMILIES.some(([f]) => f === manual)) return deviceOf(manual);
    return this.detected;
  }

  /** Short description for the status bar, e.g. "Ubuntu 24.04 LTS (x86_64)". */
  deviceText(): string {
    const d = this.device();
    if (!d) return this.detecting ? t("Detecting system ...") : "";
    return [d.name, d.arch ? `(${d.arch})` : ""].filter(Boolean).join(" ");
  }

  private async setDeviceType(family: string) {
    this.session.deviceType = family;
    const stored = state.session(this.session.id);
    if (stored) {
      try {
        await api.saveSession({ ...stored, deviceType: family }, null);
        await state.reloadStore();
      } catch (e) {
        toast(errorText(e), "error");
      }
    }
    this.host.onTabChanged(this);
  }

  /** "Commands" menu: ready-made commands for the device plus the user's own snippets. */
  commandItems(): MenuItem[] {
    const d = this.device();
    const items: MenuItem[] = [];
    const preview = (c: string) => (c.length > 34 ? `${c.slice(0, 32)}...` : c);
    if (d) {
      items.push({ label: this.deviceText(), icon: "info", disabled: true });
      for (const g of commandGroups(d)) {
        items.push({
          label: g.label,
          submenu: g.items.map((c) => ({
            label: c.label,
            icon: c.run ? "play" : "edit",
            shortcut: preview(c.command),
            action: () => this.sendSnippet(c.command, c.run),
          })),
        });
      }
    } else {
      items.push({ label: this.detecting ? t("Detecting system ...") : t("System not detected - choose the device type below"), icon: "info", disabled: true });
    }
    const snippets = state.settings.snippets;
    items.push(SEP, {
      label: t("My commands"),
      icon: "snippet",
      submenu: snippets.length
        ? snippets.map((sn) => ({ label: sn.name, shortcut: preview(sn.command), action: () => this.sendSnippet(sn.command, sn.run) }))
        : [{ label: t("No own commands yet (Settings > My commands)"), disabled: true }],
    });
    items.push({
      label: t("Device type"),
      icon: "server",
      submenu: [
        { label: this.detected ? t("Automatic ({0})", this.detected.name) : t("Automatic"), checked: !this.session.deviceType, action: () => void this.setDeviceType("") },
        SEP,
        ...FAMILIES.map(([f, label]): MenuItem => ({ label, checked: this.session.deviceType === f, action: () => void this.setDeviceType(f) })),
      ],
    });
    return items;
  }

  /** Append a public key to ~/.ssh/authorized_keys on this server (like ssh-copy-id). */
  async installKey() {
    if (!this.connId || this.session.protocol !== "ssh") return;
    const key = await pickKey(t("Install public key on {0}", this.title));
    if (!key || !this.connId) return;
    try {
      await api.installPublicKey(this.connId, key.path);
    } catch (e) {
      toast(tb(errorText(e)), "error");
      return;
    }
    toast(t("Public key '{0}' installed on the server.", key.name), "success");
    const stored = state.session(this.session.id);
    if (stored && stored.keyFile !== key.path) {
      const use = await confirmDialog(t("Use key for this connection?"), t("Log in with '{0}' from now on instead of a password?", key.name), t("Use key"));
      if (use) {
        try {
          await api.saveSession({ ...stored, keyFile: key.path }, null);
          await state.reloadStore();
        } catch (e) {
          toast(errorText(e), "error");
        }
      }
    }
  }

  private reply(reply: PromptReply) {
    if (this.connId) api.promptReply(this.connId, reply).catch(() => undefined);
  }

  private closed(reason: string, error: boolean) {
    this.connId = null;
    notify(error ? "error" : "info", reason, this.title);
    this.setStatus(error ? "error" : "closed", reason);
    const color = error ? "31" : "33";
    this.term.write(`\r\n\x1b[${color}m[${reason}]\x1b[0m\r\n`);
    this.showBar(reason, error);
    if (error && state.settings.autoReconnect && this.wasConnected && this.reconnectAttempts < 10) {
      const delay = Math.min(30, 2 ** this.reconnectAttempts) * 1000;
      this.reconnectAttempts++;
      this.term.write(`\x1b[2m${t("Reconnecting in {0} s ...", String(delay / 1000))}\x1b[0m\r\n`);
      this.reconnectTimer = window.setTimeout(() => this.connect(), delay);
    }
  }

  private showBar(reason: string, error: boolean) {
    this.bar.replaceChildren(
      h("span", { class: error ? "err" : "" }, reason),
      h("button", { class: "btn small primary", onclick: () => this.connect() }, t("Reconnect"), h("kbd", {}, "Enter")),
      h("button", { class: "btn small", onclick: () => this.host.closeTab(this) }, t("Close")),
    );
    this.bar.classList.remove("hidden");
  }

  private hideBar() {
    this.bar.classList.add("hidden");
  }

  private setStatus(s: TabStatus, text: string) {
    this.status = s;
    this.statusText = text;
    this.host.onTabChanged(this);
  }

  get connected() {
    return this.status === "connected";
  }

  // ------------------------------------------------------------ input ----

  private input(data: string) {
    if (this.status === "closed" || this.status === "error") {
      if (data === "\r") this.connect();
      return;
    }
    if (!this.connId || this.status !== "connected") return;
    if (this.host.onTabInput(this, data)) return; // broadcast handled it
    this.send(data);
  }

  /** Send a snippet (through broadcast if active). */
  sendSnippet(command: string, run: boolean) {
    const data = run ? `${command.replace(/\r?\n$/, "")}\r` : command;
    if (!this.host.onTabInput(this, data)) this.send(data);
    this.focus();
  }

  send(data: string) {
    if (this.connId && this.status === "connected") {
      api.write(this.connId, data).catch(() => undefined);
    }
  }

  /** Returns false for key combos the app handles itself. */
  private keyFilter(e: KeyboardEvent): boolean {
    if (e.type !== "keydown") return true;
    const ctrlShift = e.ctrlKey && e.shiftKey && !e.altKey;
    if (ctrlShift && (e.code === "KeyC" || e.code === "KeyV" || e.code === "KeyF")) {
      e.preventDefault();
      if (e.code === "KeyC") this.copy();
      if (e.code === "KeyV") this.paste();
      if (e.code === "KeyF") this.openSearch();
      return false;
    }
    if (e.shiftKey && e.key === "Insert") {
      e.preventDefault();
      this.paste();
      return false;
    }
    if (e.ctrlKey && e.key === "Insert") {
      this.copy();
      return false;
    }
    // Let global shortcuts bubble to the app (see shortcuts in main.ts).
    if (ctrlShift && ["KeyT", "KeyW", "KeyN", "KeyK", "KeyB", "KeyD", "KeyE", "KeyP", "KeyO", "KeyS"].includes(e.code)) return false;
    if (e.key === "F11" || (e.ctrlKey && e.key === ",")) return false;
    if (e.ctrlKey && (e.key === "Tab" || e.key === "PageUp" || e.key === "PageDown")) return false;
    if (e.altKey && !e.ctrlKey && /^Digit[1-9]$/.test(e.code)) return false;
    if (e.ctrlKey && !e.shiftKey && (e.key === "+" || e.key === "-" || e.key === "=" || e.key === "0")) return false;
    return true;
  }

  copy() {
    const sel = this.term.getSelection();
    if (sel) writeText(sel).catch((e) => toast(errorText(e), "error"));
  }

  async paste() {
    let text = "";
    try {
      text = await readText();
    } catch {
      // empty clipboard or non-text content
    }
    if (text) await this.pasteText(text);
    this.focus();
  }

  /** Paste with a safety question for multi-line text (avoids running a pasted script by accident). */
  async pasteText(raw: string) {
    const text = pasteSafe(raw);
    if (!text) return;
    const lines = pasteLineCount(text);
    const limit = state.settings.pasteWarnLines;
    if (limit > 0 && lines > limit) {
      const preview = pasteLines(text, 8).join("\n");
      const ok = await confirmDialog(
        t("Paste {0} lines?", String(lines)),
        `${t("The clipboard contains several lines. Each line may be executed immediately.")}\n\n${preview}${lines > 8 ? "\n..." : ""}`,
        t("Paste"),
      );
      if (!ok) return;
    }
    this.term.paste(text);
  }

  /** Ctrl+click on a hyperlink from the server: show the target, then open it. */
  private async openRemoteLink(uri: string) {
    const target = remoteLinkTarget(uri);
    if (!target) {
      toast(t("This link is not a plain web address and was not opened."), "error");
      return;
    }
    const ok = await confirmDialog(t("Open link?"), `${t("The server set this link. Check the address before opening it.")}\n\n${target}`, t("Open"));
    if (ok) openUrl(target).catch((e) => toast(errorText(e), "error"));
  }

  sizeText() {
    return `${this.term.cols}\u00d7${this.term.rows}`;
  }

  menuItems(): MenuItem[] {
    const items: MenuItem[] = [];
    if (!this.session.id && this.session.protocol !== "local") {
      items.push({ label: t("Save as connection ..."), icon: "save", action: () => this.host.saveTab(this) });
    }
    if (this.session.protocol === "ssh") {
      items.push({ label: t("Open SFTP browser"), icon: "folderOpen", action: () => this.host.openSftp(this.session) });
      items.push({ label: t("Install public key ..."), icon: "key", disabled: !this.connected, action: () => void this.installKey() });
    }
    return items;
  }

  private showMenu(x: number, y: number) {
    const hasSel = this.term.hasSelection();
    contextMenu(x, y, [
      { label: t("Copy"), icon: "copy", shortcut: "Ctrl+Shift+C", disabled: !hasSel, action: () => this.copy() },
      { label: t("Paste"), icon: "paste", shortcut: "Ctrl+Shift+V", action: () => this.paste() },
      { label: t("Select all"), action: () => this.term.selectAll() },
      SEP,
      { label: t("Commands"), icon: "zap", disabled: !this.connected, submenu: this.commandItems() },
      { label: t("Find ..."), icon: "search", shortcut: "Ctrl+Shift+F", action: () => this.openSearch() },
      { label: t("Clear scrollback"), action: () => this.term.clear() },
      { label: t("Reset terminal"), action: () => this.term.reset() },
      SEP,
      ...this.menuItems(),
      { label: t("Duplicate session"), shortcut: "Ctrl+Shift+D", action: () => this.host.duplicateTab(this) },
      { label: t("Reconnect"), icon: "refresh", action: () => this.reconnect() },
      { label: t("Close"), icon: "close", shortcut: "Ctrl+Shift+W", danger: true, action: () => this.host.closeTab(this) },
    ]);
  }

  reconnect() {
    if (this.connId) api.disconnect(this.connId);
    this.connId = null;
    this.term.write(`\r\n\x1b[2m${t("Reconnecting ...")}\x1b[0m\r\n`);
    this.connect();
  }

  // ----------------------------------------------------------- search ----

  openSearch() {
    if (this.searchBox) {
      this.searchBox.querySelector("input")?.focus();
      return;
    }
    const opts = { caseSensitive: false, regex: false };
    const input = h("input", { type: "text", placeholder: t("Find"), spellcheck: false }) as HTMLInputElement;
    const close = () => {
      this.search.clearDecorations();
      this.searchBox?.remove();
      this.searchBox = null;
      this.focus();
    };
    const next = (back = false) => {
      if (!input.value) return;
      const found = back ? this.search.findPrevious(input.value, opts) : this.search.findNext(input.value, opts);
      input.classList.toggle("notfound", !found);
    };
    input.addEventListener("keydown", (e) => {
      if (e.key === "Enter") {
        e.preventDefault();
        next(e.shiftKey);
      } else if (e.key === "Escape") {
        e.preventDefault();
        e.stopPropagation();
        close();
      }
    });
    input.addEventListener("input", () => next());
    const caseBox = h("button", {
      class: "btn icon toggle",
      title: t("Match case"),
      onclick: () => {
        opts.caseSensitive = !opts.caseSensitive;
        caseBox.classList.toggle("on", opts.caseSensitive);
        next();
      },
    }, "Aa");
    const regexBox = h("button", {
      class: "btn icon toggle",
      title: t("Regular expression"),
      onclick: () => {
        opts.regex = !opts.regex;
        regexBox.classList.toggle("on", opts.regex);
        next();
      },
    }, ".*");
    this.searchBox = h(
      "div",
      { class: "term-search" },
      input,
      caseBox,
      regexBox,
      h("button", { class: "btn icon", title: t("Previous"), onclick: () => next(true) }, "↑"),
      h("button", { class: "btn icon", title: t("Next"), onclick: () => next() }, "↓"),
      h("button", { class: "btn icon", title: t("Close"), onclick: close }, "✕"),
    );
    this.el.append(this.searchBox);
    const sel = this.term.getSelection();
    if (sel && !sel.includes("\n")) input.value = sel;
    input.focus();
    input.select();
  }

  // ----------------------------------------------------------- layout ----

  private scheduleFit() {
    cancelAnimationFrame(this.resizeTimer);
    this.resizeTimer = requestAnimationFrame(() => this.fitNow());
  }

  fitNow(force = false) {
    if (this.disposed || !this.termEl.offsetParent) return; // hidden tab
    try {
      this.fit.fit();
    } catch {
      return;
    }
    const size = `${this.term.cols}x${this.term.rows}`;
    if ((force || size !== this.lastSize) && this.connId && this.status === "connected") {
      api.resize(this.connId, this.term.cols, this.term.rows).catch(() => undefined);
    }
    if (size !== this.lastSize) {
      this.lastSize = size;
      this.host.onTabChanged(this);
    }
  }

  focus() {
    this.term.focus();
  }

  show() {
    this.bell = false;
    requestAnimationFrame(() => {
      this.fitNow();
      this.focus();
    });
  }

  dispose() {
    this.disposed = true;
    this.generation++;
    clearTimeout(this.reconnectTimer);
    this.observer.disconnect();
    if (this.connId) api.disconnect(this.connId);
    this.connId = null;
    this.term.dispose();
    this.el.remove();
  }
}
