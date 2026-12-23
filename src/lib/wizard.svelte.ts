/** The wizard: which step is open, what each step found, and the actions behind its buttons. */
import { apiReady, type Api } from "./api";
import { COUNTRY_CODES } from "./countries";
import { t } from "./i18n/index.svelte";
import { stage, toggle, type Stage } from "./platform";
import { prefs } from "./prefs.svelte";
import type {
  AccessStatus,
  AppInfo,
  FlashDevice,
  FlashReport,
  Found,
  JobEvent,
  MiniPcie,
  Phase,
  Prepared,
  Release,
  Settings,
  UsbBoard,
} from "./types";

export const STEPS = ["welcome", "image", "settings", "jumper", "connect", "write", "restart", "start", "done"] as const;
export type StepId = (typeof STEPS)[number];
/** The steps in the three parts the user goes through: getting ready at the computer, writing at
 * the FIBER, and its start. The step list shows them as groups. */
export const PHASES: { id: "prepare" | "write" | "start"; steps: StepId[] }[] = [
  { id: "prepare", steps: ["welcome", "image", "settings"] },
  { id: "write", steps: ["jumper", "connect", "write"] },
  { id: "start", steps: ["restart", "start", "done"] },
];
/** The glyph each step goes by, in the step list and at the head of its page. */
export const STEP_ICONS: Record<StepId, string> = {
  welcome: "list-checks",
  image: "package",
  settings: "sliders",
  jumper: "toggle-left",
  connect: "usb",
  write: "drive",
  restart: "power",
  start: "timer",
  done: "circle-check",
};
/** What happens with Wi-Fi: set now, set later from the phone app, or not used. The Ethernet
 * cable is no choice: it always works (DHCP), whatever is chosen here. */
export type Network = "wifi" | "phone" | "none";
/** What a write put on a FIBER that its last steps show: how to log in, its network, its
 * components. */
export interface Written {
  username: string;
  password: string;
  network: Network;
  ssid: string;
  components: string[];
  mqttLan: boolean;
  mqttTls: boolean;
  /** Every setting, to tell whether any was changed since. */
  all: string;
}
/** Whether "Wi-Fi later from my phone" is offered. It needs the platform's Bluetooth, which
 * comes with its task T29; until then the choice is hidden. */
export const PHONE_SETUP = false;

/** How many FIBERs can be written at once (the app's backend holds the same limit). */
export const MAX_DEVICES = 8;

export interface Job<T> {
  busy: boolean;
  phase: Phase | null;
  /** When this phase began (ms), to tell when one takes unusually long. */
  since: number;
  done: number;
  total: number;
  result: T | null;
  error: string | null;
  /** Stopped with Cancel: nothing of it is done, and nothing failed. */
  cancelled: boolean;
  log: string[];
}

function job<T>(): Job<T> {
  return {
    busy: false,
    phase: null,
    since: Date.now(),
    done: 0,
    total: 0,
    result: null,
    error: null,
    cancelled: false,
    log: [],
  };
}

function apply<T>(j: Job<T>, e: JobEvent) {
  if (e.type === "phase") {
    j.phase = e.phase;
    j.since = Date.now();
    j.done = 0;
    j.total = 0;
  } else if (e.type === "progress") {
    j.phase = e.phase;
    j.done = e.done;
    j.total = e.total;
  } else {
    j.log = [...j.log.slice(-199), e.line];
  }
}

/** The end of a CM4's serial number, by which one FIBER is told from another: in boot mode a board
 * reports only these 8 characters, with its memory connected all 16. Null when it says nothing. */
function serialEnd(serial: string | null): string | null {
  const s = serial?.trim().toLowerCase() ?? "";
  return /^[0-9a-f]{8,}$/.test(s) ? s.slice(-8) : null;
}

const HOST = /^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$/;
const USER = /^[a-z][a-z0-9_-]{0,31}$/;
/** Accounts the image already has, Raspberry Pi OS's and the FIBER platform's (as in firstboot.rs,
 * which says what a login under one of these names would do). */
export const SYSTEM_USERS = ["root", "daemon", "bin", "sys", "sync", "games", "man", "lp", "mail", "news", "uucp",
  "proxy", "www-data", "backup", "list", "irc", "nobody", "messagebus", "sshd", "avahi", "polkitd", "systemd-network",
  "systemd-timesync", "dhcpcd", "dnsmasq", "mosquitto", "fiber-agent", "nodered", "chirpstack", "gatewaybridge",
  "redis"];
const TIMEZONE = /^[A-Za-z0-9/_+-]+$/;
const utf8 = (s: string) => new TextEncoder().encode(s).length;
/** The newer version whose notice the user closed; the one after it shows again. */
const DISMISSED_KEY = "fiber-setup.update.dismissed";

function readDismissed(): string | null {
  try {
    return localStorage.getItem(DISMISSED_KEY);
  } catch {
    return null;
  }
}

export class Wizard {
  api: Api | null = null;
  /** The browser preview, without the app's backend. */
  simulated = $state(false);
  step = $state<StepId>("welcome");
  reached = $state(0);
  info = $state.raw<AppInfo | null>(null);
  failed = $state<string | null>(null);

  image = $state<Job<Prepared>>(job<Prepared>());
  form = $state({
    hostname: "fiber",
    username: "fiber",
    // Pre-filled, like the user name: a FIBER can be set up without typing anything. The page
    // says so, and the last page shows both again.
    password: "hardwario",
    password2: "hardwario",
    // The Ethernet cable always works; Wi-Fi is what the user adds.
    network: "none" as Network,
    ssid: "",
    wifiPassword: "",
    hidden: false,
    country: "CZ",
    timezone: "",
    useSshKey: true,
    /** The ticked components of the FIBER platform, with what they require; filled from the
     * release's default when the app starts. None: a plain Raspberry Pi OS. */
    components: [] as string[],
    mqttLan: false,
    mqttTls: false,
    minipcie: "none" as MiniPcie,
  });
  /** A field shows its error only after the user left it or pressed Next. */
  touched = $state<Record<string, boolean>>({});

  /** The FIBERs on USB now, in boot mode or with their memory connected. */
  boards = $state.raw<UsbBoard[]>([]);
  access = $state.raw<AccessStatus | null>(null);
  accessBusy = $state(false);
  accessError = $state<string | null>(null);
  /** USB ports of FIBERs the user unticked: found, but not to be written. */
  skipped = $state<string[]>([]);
  /** Several FIBERs are written all at once, or one after another. */
  together = $state(true);

  /** The write of each FIBER, by its USB port: what it is doing, and how it ended. */
  jobs = $state<Record<string, Job<FlashReport>>>({});
  /** The FIBERs written in this round whose USB port has another one now. */
  private moved = $state.raw<{ port: string; job: Job<FlashReport>; settings: Written }[]>([]);
  /** The name each FIBER was sent with, by its USB port (null: named after its serial number). */
  private sentAs = $state.raw<Record<string, string | null>>({});
  /** The names given in the rounds before this one. */
  private namedBefore = $state.raw<string[]>([]);
  /** From the press of Write until the last FIBER of it is through. */
  batch = $state(false);
  /** What each write put on its FIBER, by USB port, for the last steps. The settings can be
   * changed between two writes; a FIBER keeps those it was written with. */
  writtenWith = $state.raw<Record<string, Written>>({});
  /** Where each written FIBER was found on the network, by its name. */
  found = $state.raw<Record<string, Found>>({});
  /** How far each written FIBER's first start is, by its name. */
  stages = $state.raw<Record<string, Stage>>({});
  /** A stage that ends the installation is shown once it was read twice in a row: while Avahi
   * registers a changed record it answers nothing for a moment, which can look like the end. */
  private ending: Record<string, Stage> = {};
  searchSince = $state(0);
  /** A newer version of FIBER Setup, when there is one. */
  update = $state.raw<Release | null>(null);
  private dismissed = $state(readDismissed());

  get index(): number {
    return STEPS.indexOf(this.step);
  }

  async init() {
    try {
      this.api = await apiReady;
      this.simulated = this.api.simulated;
      const info = await this.api.appInfo();
      this.info = info;
      prefs.systemLang = info.defaults.language;
      prefs.apply();
      this.form.hostname = info.defaults.hostname;
      this.form.username = info.defaults.username;
      // A region the list does not have would leave the country menu blank.
      this.form.country = COUNTRY_CODES.includes(info.defaults.country) ? info.defaults.country : "CZ";
      this.form.timezone = info.defaults.timezone ?? "";
      this.form.useSshKey = !!info.defaults.ssh_key;
      this.form.components = info.platform?.default ?? [];
      await this.api.onImage(
        (e) => apply(this.image, e),
        (d) => {
          // Stopped with Cancel: not ready, and nothing failed.
          if (d.cancelled) return void Object.assign(this.image, { ...job<Prepared>(), cancelled: true, log: this.image.log });
          this.image.busy = false;
          this.image.result = d.result;
          this.image.error = d.error;
        },
      );
      await this.api.onFlash(
        (port, e) => apply((this.jobs[port] ??= job<FlashReport>()), e),
        (port, d) => {
          const j = (this.jobs[port] ??= job<FlashReport>());
          // Stopped with Cancel: the FIBER is as if it had not been written, its log aside.
          if (d.cancelled) return void Object.assign(j, { ...job<FlashReport>(), cancelled: true, log: j.log });
          j.busy = false;
          j.result = d.result;
          j.error = d.error;
        },
        () => (this.batch = false),
      );
      await this.api.onUpdate((release) => (this.update = release));
      // What a check found before the window was listening.
      this.update = (await this.api.updateAvailable()) ?? this.update;
      const s = await this.api.imageStatus();
      if (s.prepared) this.image.result = s.prepared;
      else if (s.status.ready) this.prepareImage(null);
    } catch (e) {
      this.failed = String(e);
    }
  }

  go(step: StepId) {
    const i = STEPS.indexOf(step);
    if (i > this.reached) return;
    this.leave(step);
    this.step = step;
  }

  next() {
    if (!this.canNext) {
      this.touched = Object.fromEntries(Object.keys(this.errors).map((k) => [k, true]));
      return;
    }
    const i = this.index + 1;
    if (i >= STEPS.length) return;
    this.leave(STEPS[i]);
    this.step = STEPS[i];
    this.reached = Math.max(this.reached, i);
    this.onEnter();
  }

  back() {
    if (this.index === 0 || this.writing) return;
    this.leave(STEPS[this.index - 1]);
    this.step = STEPS[this.index - 1];
  }

  /** On the way from the Write step: a write that failed or was stopped is forgotten, so that
   * coming back (to the same FIBER, perhaps with other settings) starts as the first time did.
   * The FIBERs that are written stay written. */
  private leave(to: StepId) {
    if (this.step !== "write" || to === "write" || this.writing) return;
    this.jobs = Object.fromEntries(Object.entries(this.jobs).filter(([, j]) => j.result));
  }

  /** Work a step starts by itself when it opens. */
  private onEnter() {
    if (this.step === "image" && !this.image.result && !this.image.busy) this.prepareImage(null);
    if (this.step === "start") this.searchSince = Date.now();
  }

  get canNext(): boolean {
    switch (this.step) {
      case "image":
        return !!this.image.result && !this.image.busy;
      case "settings":
        return Object.keys(this.errors).length === 0;
      case "connect":
        return this.targets.length > 0 && !!this.access?.rules_installed;
      case "write":
        return this.done.length > 0 && !this.writing;
      default:
        return true;
    }
  }

  /** Whether the chosen settings install the FIBER platform. */
  get installFiber(): boolean {
    return this.form.components.length > 0;
  }

  /** Ticks or unticks a component; what it requires comes with it. */
  tick(id: string, on: boolean) {
    this.form.components = toggle(id, on, this.form.components, this.info?.platform?.components ?? []);
  }

  /** Mirrors `Settings::validate` in Rust, which has the last word. */
  get errors(): Record<string, string> {
    const f = this.form;
    const e: Record<string, string> = {};
    // With the FIBER platform the name comes from the serial number; the field is not shown.
    if (!this.installFiber && !HOST.test(f.hostname)) e.hostname = "hostname";
    if (!USER.test(f.username) || SYSTEM_USERS.includes(f.username)) e.username = "user";
    if ([...f.password].length < 8) e.password = "password";
    else if (f.password !== f.password2) e.password2 = "passwordAgain";
    if (f.network === "wifi") {
      if (!f.ssid || utf8(f.ssid) > 32) e.ssid = "ssid";
      const p = f.wifiPassword;
      const hex64 = /^[0-9a-fA-F]{64}$/.test(p);
      if (p && !hex64 && (utf8(p) < 8 || utf8(p) > 63)) e.wifiPassword = "wifiPassword";
    }
    if (!COUNTRY_CODES.includes(f.country)) e.country = "country";
    if (f.timezone.trim() && !TIMEZONE.test(f.timezone.trim())) e.timezone = "timezone";
    if (f.network === "phone" && !this.installFiber) e.network = "phone";
    return e;
  }

  settings(): Settings {
    const f = this.form;
    return {
      // Only used with the FIBER platform when the serial number is unknown.
      hostname: this.installFiber && !HOST.test(f.hostname) ? "fiber" : f.hostname,
      username: f.username,
      password: f.password,
      ssh_key: f.useSshKey ? (this.info?.defaults.ssh_key ?? null) : null,
      wifi: f.network === "wifi" ? { ssid: f.ssid, password: f.wifiPassword, hidden: f.hidden } : null,
      country: f.country,
      timezone: f.timezone.trim() || null,
      components: f.components,
      // The network listeners are Mosquitto's: without it there is nothing to open.
      mqtt_lan: f.mqttLan && f.components.includes("mosquitto"),
      mqtt_tls: f.mqttTls && f.components.includes("mosquitto"),
      minipcie: this.installFiber ? f.minipcie : "none",
    };
  }

  prepareImage(file: string | null) {
    if (!this.api || this.image.busy) return;
    Object.assign(this.image, { ...job<Prepared>(), busy: true });
    this.api.imagePrepare(file).catch((e) => {
      this.image.busy = false;
      this.image.error = String(e);
    });
  }

  async pickImage() {
    const file = await this.api?.pickImage();
    if (file) this.prepareImage(file);
  }

  /** Calls `look` now and then again `every` ms after each look has finished, until the returned
   * function is called: a slow look never has a second one started behind it. */
  watchUsb(every: number, looked: () => void = () => {}): () => void {
    let stop = false;
    const loop = async () => {
      while (!stop) {
        try {
          await this.refreshUsb();
          looked();
        } catch {
          // A look that failed is tried again like any other.
        }
        await new Promise((r) => setTimeout(r, every));
      }
    };
    loop();
    return () => (stop = true);
  }

  async refreshUsb() {
    if (!this.api) return;
    this.api.atStep?.(this.step);
    const [boards, access] = await Promise.all([this.api.usbBoards(), this.api.accessStatus()]);
    this.makeRoom(boards);
    this.boards = boards;
    this.access = access;
  }

  /** Another FIBER on the port of a written one is a new one, to be written too: the result of the
   * first moves aside. Without both serial numbers it is taken for the same one, which comes back
   * in boot mode when RESET was pressed with the jumper still on BOOT. */
  private makeRoom(boards: UsbBoard[]) {
    if (this.writing) return;
    for (const { port, serial } of boards) {
      const job = this.jobs[port];
      const now = serialEnd(serial);
      const before = serialEnd(job?.result?.serial ?? null);
      if (!now || !before || now === before) continue;
      this.moved = [...this.moved, { port, job, settings: this.writtenWith[port] ?? this.current }];
      delete this.jobs[port];
    }
  }

  /** Whether a FIBER on USB was written in this round, on this port or on another. */
  isWritten(b: UsbBoard): boolean {
    const serial = serialEnd(b.serial);
    return !!this.jobs[b.port]?.result || (!!serial && this.done.some((d) => serialEnd(d.report.serial) === serial));
  }

  /** The USB ports the Write button writes: the FIBERs on USB that are not written yet and that
   * the user did not untick (one FIBER alone is always the one), up to the limit. A failed one
   * is among them again, and so is one connected since, or one that was over the limit before. */
  get toWrite(): string[] {
    const alone = this.boards.length === 1;
    return this.boards
      .filter((b) => !this.isWritten(b) && (alone || !this.skipped.includes(b.port)))
      .slice(0, MAX_DEVICES)
      .map((b) => b.port);
  }

  /** The chosen FIBERs: those to write, and those on USB that are written already. */
  get targets(): UsbBoard[] {
    const next = this.toWrite;
    return this.boards.filter((b) => next.includes(b.port) || this.isWritten(b));
  }

  /** Whether a FIBER on USB is among those to write. */
  chosen(port: string): boolean {
    return this.targets.some((b) => b.port === port);
  }

  /** A FIBER that is not unticked and still is not written: one more than fit. */
  overLimit(port: string): boolean {
    return !this.skipped.includes(port) && !this.chosen(port);
  }

  /** Ticks or unticks a FIBER in the list. */
  choose(port: string, write: boolean) {
    this.skipped = write ? this.skipped.filter((p) => p !== port) : [...new Set([...this.skipped, port])];
  }

  /** A write is going on. */
  get writing(): boolean {
    return this.batch || Object.values(this.jobs).some((j) => j.busy);
  }

  /** The FIBERs that are written and read back, in the order they were started, each with the
   * settings it was written with. */
  get done(): { port: string; report: FlashReport; settings: Written }[] {
    const here = Object.entries(this.jobs).map(([port, job]) => ({ port, job, settings: this.writtenWith[port] }));
    return [...this.moved, ...here].flatMap(({ port, job, settings }) =>
      job.result ? [{ port, report: job.result, settings: settings ?? this.current }] : [],
    );
  }

  /** What a write would put on a FIBER now. */
  get current(): Written {
    const f = this.form;
    return {
      username: f.username,
      password: f.password,
      network: f.network,
      ssid: f.ssid,
      components: [...f.components],
      mqttLan: f.mqttLan && f.components.includes("mosquitto"),
      mqttTls: f.mqttTls && f.components.includes("mosquitto"),
      all: JSON.stringify(this.settings()),
    };
  }

  /** A setting was changed since a FIBER of this round was written: it keeps its own. */
  get changed(): boolean {
    const now = this.current.all;
    return this.done.some((d) => d.settings.all !== now);
  }

  /** What the Write step shows a line for: every FIBER written or tried, then those to come. Each
   * with the name it has or will get (null: named after its serial number once it is written). A
   * port is there twice when its written FIBER was replaced with another. */
  get lines(): { port: string; job: Job<FlashReport> | null; name: string | null }[] {
    const next = this.toWrite.filter((port) => !this.jobs[port]?.busy);
    const names = this.nextNames(next.length);
    const given = [...names, ...this.done.map((d) => d.report.hostname)];
    const ports = [...new Set([...Object.keys(this.jobs), ...this.toWrite])];
    return [
      ...this.moved.map(({ port, job }) => ({ port, job, name: job.result?.hostname ?? null })),
      ...ports.map((port) => {
        const job = this.jobs[port] ?? null;
        if (job?.result) return { port, job, name: job.result.hostname };
        if (next.includes(port)) return { port, job, name: names[next.indexOf(port)] };
        // Being written, or failed and off USB: the name it was sent with, unless another has it.
        const sent = this.sentAs[port] ?? null;
        return { port, job, name: given.includes(sent) ? null : sent };
      }),
    ];
  }

  /** The name from the settings (0), and those that count on from it: fiber, fiber-2, fiber-3;
   * bench-07, bench-08. The first is always as it was typed. */
  nameAt(n: number): string {
    const typed = this.form.hostname;
    if (n === 0) return typed;
    // More digits are a date or a serial number, not the number of a FIBER.
    const [, base, digits] = typed.match(/^(.*?)-(\d{1,6})$/) ?? [null, typed, "1"];
    const number = `-${String(Number(digits) + n).padStart(digits.length, "0")}`;
    return base.slice(0, 63 - number.length).replace(/-+$/, "") + number;
  }

  /** The names the next `count` FIBERs get; null with the FIBER platform, which names each after
   * its serial number. No name of this round is given again: two FIBERs with one name would both
   * be <name>.local. Nor is one of an earlier round, unless it was typed in. */
  private nextNames(count: number): (string | null)[] {
    if (this.installFiber) return Array<null>(count).fill(null);
    const writing = Object.keys(this.jobs).filter((port) => this.jobs[port].busy);
    const taken = new Set([...this.done.map((d) => d.report.hostname), ...writing.map((port) => this.sentAs[port])]);
    const names: string[] = [];
    for (let n = 0; names.length < count; n++) {
      const name = this.nameAt(n);
      if (!taken.has(name) && (n === 0 || !this.namedBefore.includes(name))) names.push(name);
    }
    return names;
  }

  async allowAccess() {
    if (!this.api) return;
    this.accessBusy = true;
    this.accessError = null;
    try {
      this.access = await this.api.accessInstall();
    } catch (e) {
      this.accessError = String(e);
    } finally {
      this.accessBusy = false;
    }
  }

  /** Writes the chosen FIBERs that are not written yet. */
  startFlash() {
    const ports = this.toWrite;
    if (!this.api || ports.length === 0 || this.writing) return;
    const fail = (error: string) => {
      for (const port of ports) this.jobs[port] = { ...job<FlashReport>(), error };
    };
    // The sidebar can reach this step past a half-edited form; never write unchecked settings.
    if (Object.keys(this.errors).length) return fail(t().write.checkSettings);
    const now = this.current;
    this.writtenWith = { ...this.writtenWith, ...Object.fromEntries(ports.map((port) => [port, now])) };
    const names = this.nextNames(ports.length);
    const devices: FlashDevice[] = ports.map((port, i) => ({ port, hostname: names[i] }));
    this.sentAs = { ...this.sentAs, ...Object.fromEntries(devices.map((d) => [d.port, d.hostname])) };
    for (const port of ports) this.jobs[port] = { ...job<FlashReport>(), busy: true };
    this.batch = true;
    const { macPrompt, closing } = t().write;
    const together = this.together || devices.length === 1;
    this.api.flashStart(this.settings(), devices, together, macPrompt, closing).catch((e) => {
      this.batch = false;
      fail(String(e));
    });
  }

  cancel() {
    this.api?.cancel();
  }

  /** The newer version to tell about on the Welcome page: not one whose notice was closed. */
  get updateNotice(): Release | null {
    return this.update && this.update.version !== this.dismissed ? this.update : null;
  }

  dismissUpdate() {
    if (!this.update) return;
    this.dismissed = this.update.version;
    try {
      localStorage.setItem(DISMISSED_KEY, this.update.version);
    } catch {
      // Closed for this session only.
    }
  }

  openRelease() {
    this.api?.openRelease().catch(() => {});
  }

  /** Puts a text (the login command) on the clipboard. */
  async copy(text: string) {
    await this.api?.copyText(text);
  }

  /** Each written FIBER by the name it has on the network from its first start (fiber-<serial>
   * with the FIBER platform, else the one it was given), with the settings it was written with.
   * Before anything is written: the name and the settings of the form. */
  get fibers(): { name: string; settings: Written }[] {
    const fibers = this.done.map((d) => ({ name: d.report.hostname, settings: d.settings }));
    return fibers.length > 0 ? fibers : [{ name: this.form.hostname, settings: this.current }];
  }

  get names(): string[] {
    return this.fibers.map((f) => f.name);
  }

  /** Looks for every written FIBER under its name, all at the same time; for one with the FIBER
   * platform also how far its first start is. */
  async search() {
    if (!this.api) return;
    const api = this.api;
    const looked = await Promise.all(
      this.fibers.map(async ({ name, settings }) => {
        const progress = settings.components.length > 0;
        return [name, progress, await api.findDevice(name, progress)] as const;
      }),
    );
    this.found = Object.fromEntries(looked.flatMap(([name, , found]) => (found ? [[name, found]] : [])));
    const stages = { ...this.stages };
    for (const [name, progress, found] of looked) {
      if (!found || !progress) continue;
      const before = stages[name] ?? null;
      const next = stage(found, before);
      const ends = next.kind === "ready" || next.kind === "partly" || next.kind === "applyFailed";
      const same = (a: Stage | undefined) => !!a && JSON.stringify(a) === JSON.stringify(next);
      if (ends && before && !same(before) && !same(this.ending[name])) {
        this.ending[name] = next;
        continue;
      }
      delete this.ending[name];
      stages[name] = next;
    }
    this.stages = stages;
  }

  /** More FIBERs with the same settings: back to the jumper, the passwords kept for this session. */
  another() {
    this.namedBefore = [...this.namedBefore, ...this.names];
    // Without the FIBER platform the names go on with the next free one (fiber, fiber-2, ...).
    if (!this.installFiber) {
      let n = 0;
      while (this.namedBefore.includes(this.nameAt(n))) n++;
      this.form.hostname = this.nameAt(n);
    }
    this.writtenWith = {};
    this.sentAs = {};
    this.moved = [];
    this.api?.nextBoard?.();
    this.jobs = {};
    this.batch = false;
    this.found = {};
    this.stages = {};
    this.ending = {};
    this.skipped = [];
    this.reached = STEPS.indexOf("jumper");
    this.step = "jumper";
  }
}

export const wizard = new Wizard();
