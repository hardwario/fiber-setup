import { beforeEach, describe, expect, it, vi } from "vitest";
import firstboot from "../../crates/fiber-setup-core/src/firstboot.rs?raw";
import type { Api } from "./api";
import type { Done, FlashDevice, FlashReport, Found, Prepared, Release, Settings, UsbBoard } from "./types";

/** The app's backend for these tests: what is on USB is set by hand, a write waits until the test
 * says how each FIBER of it ended. */
const bench = vi.hoisted(() => ({
  boards: [] as UsbBoard[],
  writes: [] as FlashDevice[][],
  /** The settings of each write. */
  sent: [] as Settings[],
  /** Why the backend does not even start a write. */
  refuses: null as string | null,
  ended: (_port: string, _d: Done<FlashReport>): void => {},
  finished: (): void => {},
  /** The images asked for (null: the official one), and what ends getting one ready. */
  images: [] as (string | null)[],
  imageEnded: (_d: Done<Prepared>): void => {},
  /** The FIBERs on the network, by name. */
  network: {} as Record<string, Found>,
  release: null as Release | null,
}));

vi.mock("./api", () => {
  const api: Partial<Api> = {
    simulated: true,
    appInfo: async () => ({
      version: "0.0.0",
      os: "linux",
      image: { id: "", name: "", version: "", url: "", sha256: "", size: 0, unpacked_size: 0, unpacked_sha256: "", file_name: "" },
      platform: null,
      tools_found: true,
      defaults: {
        hostname: "fiber",
        username: "fiber",
        country: "CZ",
        timezone: null,
        ssh_key: null,
        ssh_key_path: null,
        language: "en",
      },
    }),
    imageStatus: async () => ({ status: { image: {} as never, ready: false }, prepared: null }),
    accessStatus: async () => ({ rules_installed: true, pkexec: true }),
    usbBoards: async () => bench.boards,
    flashStart: async (settings, devices) => {
      if (bench.refuses) throw bench.refuses;
      bench.sent.push(settings);
      bench.writes.push(devices);
    },
    imagePrepare: async (file) => void bench.images.push(file),
    onImage: async (_event, ended) => {
      bench.imageEnded = ended;
      return () => {};
    },
    findDevice: async (name) => bench.network[name] ?? null,
    onFlash: async (_event, ended, finished) => {
      bench.ended = ended;
      bench.finished = finished;
      return () => {};
    },
    updateAvailable: async () => bench.release,
    onUpdate: async () => () => {},
  };
  return { apiReady: Promise.resolve(api) };
});

// The page the theme is set on; these tests run without a browser.
vi.stubGlobal("document", { documentElement: { dataset: {} } });

const { SYSTEM_USERS, Wizard } = await import("./wizard.svelte");
type Wizard = InstanceType<typeof Wizard>;

/** CM4 serial numbers as the gadget gives them; the boot ROM gives their last 8 characters. */
const A = "10000000a1b2c3d4";
const B = "100000005e6f7a8b";
const C = "10000000c9d0e1f2";

const inBoot = (port: string, serial: string | null): UsbBoard => ({
  port,
  kind: "boot",
  product_id: "2711",
  serial: serial && serial.slice(-8),
});
const asDisk = (port: string, serial: string | null): UsbBoard => ({ port, kind: "gadget", product_id: "0104", serial });

/** A wizard with the FIBERs on USB, their name typed in, and no component of the platform. */
async function start(hostname: string, boards: UsbBoard[]): Promise<Wizard> {
  const w = new Wizard();
  await w.init();
  expect(w.failed).toBeNull();
  w.form.hostname = hostname;
  await connect(w, boards);
  return w;
}

/** What is on USB from now on, seen by the wizard. */
async function connect(w: Wizard, boards: UsbBoard[]) {
  bench.boards = boards;
  await w.refreshUsb();
}

/** Presses Write and ends it: each port with its CM4's serial number, or with an error. Gives the
 * names the FIBERs were sent with. */
function write(w: Wizard, ends: Record<string, { serial: string | null } | "failed">): (string | null)[] {
  w.startFlash();
  const devices = bench.writes.at(-1) ?? [];
  expect(devices.map((d) => d.port).sort()).toEqual(Object.keys(ends).sort());
  for (const { port, hostname } of devices) {
    const end = ends[port];
    const ok = end !== "failed";
    const report: FlashReport | null = ok
      ? {
          disk: "/dev/sdb",
          disk_size: 8e9,
          serial: end.serial,
          hub_name: null,
          hostname: hostname ?? `fiber-${end.serial?.slice(-8)}`,
          written: 1,
          instance_id: "",
          seconds: 200,
        }
      : null;
    bench.ended(port, { ok, result: report, error: ok ? null : "the cable", cancelled: false });
  }
  bench.finished();
  return devices.map((d) => d.hostname);
}

beforeEach(() => {
  bench.boards = [];
  bench.writes = [];
  bench.sent = [];
  bench.refuses = null;
  bench.images = [];
  bench.network = {};
  bench.release = null;
});

describe("the names of FIBERs without the FIBER platform", () => {
  /** What Rust takes as a name (`Settings::validate`). */
  const HOST = /^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$/;
  const long = (n: number) => "a".repeat(n);

  it.each([
    ["fiber", "fiber-2", "fiber-3"],
    ["fiber-1", "fiber-2", "fiber-3"],
    ["fiber-01", "fiber-02", "fiber-03"],
    ["bench-0", "bench-1", "bench-2"],
    ["bench-09", "bench-10", "bench-11"],
    ["rack-2026-001", "rack-2026-002", "rack-2026-003"],
    ["bench-999999", "bench-1000000", "bench-1000001"],
    // Too long to count with: a serial number or a date, not the number of a FIBER.
    ["dev-20261223123456789", "dev-20261223123456789-2", "dev-20261223123456789-3"],
    ["7", "7-2", "7-3"],
    // The longest name there may be: the number takes the place of its end.
    [long(63), `${long(61)}-2`, `${long(61)}-3`],
    [long(62), `${long(61)}-2`, `${long(61)}-3`],
    [`${long(60)}-9`, `${long(60)}-10`, `${long(60)}-11`],
    [`${long(60)}-bc`, `${long(60)}-2`, `${long(60)}-3`],
  ])("%s is kept as it is, and the next ones count on from it", async (typed, second, third) => {
    const w = await start(typed, []);
    const names = [0, 1, 2].map((n) => w.nameAt(n));
    expect(names).toEqual([typed, second, third]);
    for (const name of names) expect(name).toMatch(HOST);
  });

  it("writes one FIBER under the name that was typed", async () => {
    const w = await start("fiber-01", [inBoot("1-1", A)]);
    expect(w.lines.map((l) => l.name)).toEqual(["fiber-01"]);
    expect(write(w, { "1-1": { serial: A } })).toEqual(["fiber-01"]);
    expect(w.names).toEqual(["fiber-01"]);
  });

  it("gives a failed FIBER, written again, a name that no other has", async () => {
    const w = await start("fiber", [inBoot("1-1", A), inBoot("1-2", B), inBoot("1-3", C)]);
    expect(write(w, { "1-1": "failed", "1-2": { serial: B }, "1-3": { serial: C } })).toEqual(["fiber", "fiber-2", "fiber-3"]);
    // The page says the name before it is written.
    expect(w.lines.map((l) => [l.port, l.name])).toEqual([
      ["1-1", "fiber"],
      ["1-2", "fiber-2"],
      ["1-3", "fiber-3"],
    ]);
    expect(write(w, { "1-1": { serial: A } })).toEqual(["fiber"]);
    expect(w.names).toEqual(["fiber", "fiber-2", "fiber-3"]);
  });

  it("shows the names while they are written, also of a FIBER that is off USB for a moment", async () => {
    const w = await start("fiber", [inBoot("1-1", A), inBoot("1-2", B)]);
    w.startFlash();
    await connect(w, [inBoot("1-2", B)]);
    expect(w.lines.map((l) => l.name)).toEqual(["fiber", "fiber-2"]);
  });

  it("gives a FIBER that failed on another port the name that was typed, and shows no name twice", async () => {
    const w = await start("fiber", [inBoot("1-1", A)]);
    write(w, { "1-1": "failed" });
    await connect(w, []);
    expect(w.lines.map((l) => [l.port, l.name])).toEqual([["1-1", "fiber"]]);
    await connect(w, [inBoot("1-2", A)]);
    const lines = [
      ["1-1", null],
      ["1-2", "fiber"],
    ];
    expect(w.lines.map((l) => [l.port, l.name])).toEqual(lines);
    expect(write(w, { "1-2": { serial: A } })).toEqual(["fiber"]);
    expect(w.lines.map((l) => [l.port, l.name])).toEqual(lines);
  });

  it("shows no name twice when one is connected during a write", async () => {
    const w = await start("fiber", [inBoot("1-1", A), inBoot("1-2", B)]);
    w.startFlash();
    await connect(w, [inBoot("1-2", B), inBoot("1-3", C)]);
    expect(w.lines.map((l) => [l.port, l.name])).toEqual([
      ["1-1", "fiber"],
      ["1-2", "fiber-2"],
      ["1-3", "fiber-3"],
    ]);
  });

  it("takes a name changed between two writes as it was typed", async () => {
    const w = await start("fiber", [inBoot("1-1", A)]);
    write(w, { "1-1": { serial: A } });
    w.form.hostname = "bench";
    await connect(w, [asDisk("1-1", A), inBoot("1-2", B)]);
    expect(write(w, { "1-2": { serial: B } })).toEqual(["bench"]);
  });

  it("goes on in the next round with a name that no FIBER has yet", async () => {
    const w = await start("fiber", [inBoot("1-1", A)]);
    write(w, { "1-1": { serial: A } });
    w.another();
    expect(w.form.hostname).toBe("fiber-2");
    await connect(w, [inBoot("1-1", B)]);
    write(w, { "1-1": { serial: B } });
    w.another();
    expect(w.form.hostname).toBe("fiber-3");
  });

  it("does not give a name twice in two rounds when a FIBER failed and was left", async () => {
    const w = await start("fiber", [inBoot("1-1", A), inBoot("1-2", B)]);
    write(w, { "1-1": "failed", "1-2": { serial: B } });
    w.another();
    await connect(w, [inBoot("1-1", A), inBoot("1-2", C)]);
    expect(write(w, { "1-1": { serial: A }, "1-2": { serial: C } })).toEqual(["fiber", "fiber-3"]);
  });

  it("takes a name of an earlier round when it is typed again: the same FIBER written anew", async () => {
    const w = await start("fiber", [inBoot("1-1", A)]);
    write(w, { "1-1": { serial: A } });
    w.another();
    w.form.hostname = "fiber";
    await connect(w, [inBoot("1-1", A)]);
    expect(write(w, { "1-1": { serial: A } })).toEqual(["fiber"]);
  });

  it("leaves the names to the serial numbers with the FIBER platform", async () => {
    const w = await start("fiber", [inBoot("1-1", A), inBoot("1-2", B)]);
    w.form.components = ["mosquitto"];
    expect(w.lines.map((l) => l.name)).toEqual([null, null]);
    expect(write(w, { "1-1": { serial: A }, "1-2": { serial: B } })).toEqual([null, null]);
    expect(w.names).toEqual(["fiber-a1b2c3d4", "fiber-5e6f7a8b"]);
  });
});

describe("another FIBER on the USB port of a written one", () => {
  it("is written too, and the first one stays written", async () => {
    const w = await start("fiber", [inBoot("1-1", A)]);
    write(w, { "1-1": { serial: A } });
    await connect(w, []);
    await connect(w, [inBoot("1-1", B)]);
    expect(w.toWrite).toEqual(["1-1"]);
    expect(w.lines.map((l) => [l.port, l.name, !!l.job?.result])).toEqual([
      ["1-1", "fiber", true],
      ["1-1", "fiber-2", false],
    ]);
    expect(write(w, { "1-1": { serial: B } })).toEqual(["fiber-2"]);
    expect(w.done.map((d) => [d.report.serial, d.report.hostname])).toEqual([
      [A, "fiber"],
      [B, "fiber-2"],
    ]);
  });

  it("is written too when its memory is connected already", async () => {
    const w = await start("fiber", [inBoot("1-1", A)]);
    write(w, { "1-1": { serial: A } });
    await connect(w, [asDisk("1-1", B)]);
    expect(w.toWrite).toEqual(["1-1"]);
  });

  it("keeps each its own settings", async () => {
    const w = await start("fiber", [inBoot("1-1", A)]);
    write(w, { "1-1": { serial: A } });
    w.form.username = "admin";
    await connect(w, [inBoot("1-1", B)]);
    write(w, { "1-1": { serial: B } });
    expect(w.fibers.map((f) => [f.name, f.settings.username])).toEqual([
      ["fiber", "fiber"],
      ["fiber-2", "admin"],
    ]);
  });

  it("is told from the same one after RESET with the jumper still on BOOT", async () => {
    const w = await start("fiber", [inBoot("1-1", A)]);
    write(w, { "1-1": { serial: A } });
    for (const board of [asDisk("1-1", A), inBoot("1-1", A), inBoot("1-1", A.toUpperCase())]) {
      await connect(w, [board]);
      expect(w.toWrite).toEqual([]);
      expect(w.isWritten(board)).toBe(true);
    }
    expect(w.done.length).toBe(1);
  });

  it.each([
    ["the board on USB", A, null],
    ["the written FIBER", null, B],
  ])("is taken for the same one when the serial number of %s is not known", async (_, first, second) => {
    const w = await start("fiber", [inBoot("1-1", first)]);
    write(w, { "1-1": { serial: first } });
    await connect(w, [inBoot("1-1", second)]);
    expect(w.toWrite).toEqual([]);
    expect(w.done.length).toBe(1);
  });

  it("does not make the first one count as new when it comes back, on any port", async () => {
    const w = await start("fiber", [inBoot("1-1", A)]);
    write(w, { "1-1": { serial: A } });
    await connect(w, [inBoot("1-1", B)]);
    write(w, { "1-1": { serial: B } });
    await connect(w, [inBoot("1-1", A), inBoot("1-2", B)]);
    expect(w.toWrite).toEqual([]);
    expect(w.names).toEqual(["fiber", "fiber-2"]);
  });

  it("waits for its turn while others are still being written", async () => {
    const w = await start("fiber", [inBoot("1-1", A), inBoot("1-2", B)]);
    w.startFlash();
    const report = { serial: A, hostname: "fiber" } as FlashReport;
    bench.ended("1-1", { ok: true, result: report, error: null, cancelled: false });
    await connect(w, [inBoot("1-1", C), asDisk("1-2", B)]);
    expect(w.lines.map((l) => l.port)).toEqual(["1-1", "1-2"]);
    bench.ended("1-2", { ok: true, result: { ...report, serial: B, hostname: "fiber-2" }, error: null, cancelled: false });
    bench.finished();
    await w.refreshUsb();
    expect(w.toWrite).toEqual(["1-1"]);
    expect(w.lines.map((l) => l.name)).toEqual(["fiber", "fiber-2", "fiber-3"]);
  });

  it("is forgotten with the round", async () => {
    const w = await start("fiber", [inBoot("1-1", A)]);
    write(w, { "1-1": { serial: A } });
    await connect(w, [inBoot("1-1", B)]);
    w.another();
    expect(w.done).toEqual([]);
    expect(w.toWrite).toEqual(["1-1"]);
  });
});

describe("the login name", () => {
  it("is none of the image's own accounts, the same ones as in the core", async () => {
    const list = firstboot.match(/const SYSTEM_USERS: \[&str; \d+\] = \[([^\]]*)\]/)?.[1] ?? "";
    expect(SYSTEM_USERS).toEqual([...list.matchAll(/"([^"]+)"/g)].map((m) => m[1]));
    const w = await start("fiber", []);
    for (const name of ["chirpstack", "mosquitto", "redis", "root"]) {
      w.form.username = name;
      expect(w.errors.username, name).toBe("user");
    }
    for (const name of ["pi", "fiber", "operator"]) {
      w.form.username = name;
      expect(w.errors.username, name).toBeUndefined();
    }
  });
});

describe("the steps", () => {
  const image = { ok: true, result: { official: true } as Prepared, error: null, cancelled: false };

  it("go on only when a step is done, and say what is missing", async () => {
    const w = await start("fiber", []);
    w.next();
    expect(w.step).toBe("image");
    // The image is fetched by itself, once.
    expect(bench.images).toEqual([null]);
    w.next();
    expect(w.step).toBe("image");
    bench.imageEnded(image);
    w.next();
    expect(w.step).toBe("settings");

    w.form.password2 = "other";
    w.form.network = "wifi";
    w.next();
    expect(w.step).toBe("settings");
    expect(w.touched).toEqual({ password2: true, ssid: true });
    w.form.password2 = w.form.password;
    w.form.network = "none";
    w.next();
    w.next();
    expect(w.step).toBe("connect");

    // No FIBER yet, then one.
    w.next();
    expect(w.step).toBe("connect");
    await connect(w, [inBoot("1-1", A)]);
    w.next();
    expect(w.step).toBe("write");
    w.next();
    expect(w.step).toBe("write");
    write(w, { "1-1": { serial: A } });
    w.next();
    expect(w.step).toBe("restart");
  });

  it("lead back to any that was open, never ahead", async () => {
    const w = await start("fiber", []);
    w.go("write");
    expect(w.step).toBe("welcome");
    w.next();
    bench.imageEnded(image);
    w.next();
    w.go("welcome");
    expect(w.step).toBe("welcome");
    w.go("settings");
    expect(w.step).toBe("settings");
    w.go("jumper");
    expect(w.step).toBe("settings");
    // An image that is ready is not fetched again.
    w.go("welcome");
    w.next();
    expect(bench.images).toEqual([null]);
  });

  it("do not go on with an image that was stopped or failed", async () => {
    const w = await start("fiber", []);
    w.next();
    bench.imageEnded({ ok: false, result: null, error: "cancelled", cancelled: true });
    expect([w.image.busy, w.image.cancelled, w.image.error, w.canNext]).toEqual([false, true, null, false]);
    w.prepareImage("/tmp/my.img");
    // One at a time.
    w.prepareImage("/tmp/another.img");
    expect(bench.images).toEqual([null, "/tmp/my.img"]);
    bench.imageEnded({ ok: false, result: null, error: "no such file", cancelled: false });
    expect([w.image.busy, w.image.cancelled, w.image.error, w.canNext]).toEqual([false, false, "no such file", false]);
  });
});

describe("a write", () => {
  /** On the Write step, with these FIBERs on USB. */
  async function atWrite(boards: UsbBoard[]): Promise<Wizard> {
    const w = await start("fiber", boards);
    w.step = "write";
    w.reached = 5;
    return w;
  }

  it("that was stopped leaves the FIBER to be written, under the same name", async () => {
    const w = await atWrite([inBoot("1-1", A), inBoot("1-2", B)]);
    w.startFlash();
    expect(w.writing).toBe(true);
    // Neither back nor a second write while one is going on.
    w.back();
    w.startFlash();
    expect(w.step).toBe("write");
    expect(bench.writes.length).toBe(1);
    bench.ended("1-1", { ok: true, result: { serial: A, hostname: "fiber" } as FlashReport, error: null, cancelled: false });
    bench.ended("1-2", { ok: false, result: null, error: "cancelled", cancelled: true });
    bench.finished();
    expect(w.writing).toBe(false);
    expect([w.jobs["1-2"].cancelled, w.jobs["1-2"].error]).toEqual([true, null]);
    expect(w.toWrite).toEqual(["1-2"]);
    expect(write(w, { "1-2": { serial: B } })).toEqual(["fiber-2"]);
  });

  it("that failed is forgotten on the way from the step, one that is done is not", async () => {
    const w = await atWrite([inBoot("1-1", A), inBoot("1-2", B)]);
    write(w, { "1-1": { serial: A }, "1-2": "failed" });
    expect(w.jobs["1-2"].error).toBe("the cable");
    w.back();
    expect(w.step).toBe("connect");
    expect(Object.keys(w.jobs)).toEqual(["1-1"]);
    expect(w.names).toEqual(["fiber"]);
  });

  it("does not start with settings that are not valid", async () => {
    const w = await atWrite([inBoot("1-1", A)]);
    w.form.password = "short";
    w.startFlash();
    expect(bench.writes).toEqual([]);
    expect(w.writing).toBe(false);
    expect(w.jobs["1-1"].error).toBeTruthy();
  });

  it("that the backend refuses is over, and says why", async () => {
    const w = await atWrite([inBoot("1-1", A), inBoot("1-2", B)]);
    bench.refuses = "the image is not ready yet";
    w.startFlash();
    await vi.waitFor(() => expect(w.writing).toBe(false));
    expect(Object.values(w.jobs).map((j) => j.error)).toEqual([bench.refuses, bench.refuses]);
  });

  it("takes the FIBERs that are ticked, one alone in any case, and eight at most", async () => {
    const w = await atWrite([inBoot("1-1", A), inBoot("1-2", B)]);
    w.choose("1-1", false);
    expect(w.toWrite).toEqual(["1-2"]);
    expect([w.chosen("1-1"), w.overLimit("1-1")]).toEqual([false, false]);
    await connect(w, [inBoot("1-1", A)]);
    expect(w.toWrite).toEqual(["1-1"]);

    const nine = Array.from({ length: 9 }, (_, i) => inBoot(`2-${i + 1}`, `1000000000000${i}00`));
    await connect(w, nine);
    expect(w.toWrite.length).toBe(8);
    expect([w.overLimit("2-8"), w.overLimit("2-9")]).toEqual([false, true]);
    w.choose("2-1", false);
    expect(w.toWrite).toContain("2-9");
    w.choose("2-1", true);
    expect(w.toWrite).not.toContain("2-9");
  });

  it("tells that the settings were changed since, for the FIBERs that keep theirs", async () => {
    const w = await atWrite([inBoot("1-1", A)]);
    expect(w.changed).toBe(false);
    write(w, { "1-1": { serial: A } });
    expect(w.changed).toBe(false);
    w.form.timezone = "Europe/Prague";
    expect(w.changed).toBe(true);
    w.form.timezone = "";
    expect(w.changed).toBe(false);
  });
});

describe("the settings", () => {
  it("are checked as the core checks them", async () => {
    const w = await start("fiber", []);
    const f = w.form;
    f.network = "wifi";
    const wrong = (change: Partial<typeof f>) => {
      const before = { ...f };
      Object.assign(f, { ssid: "Office", wifiPassword: "correct horse" }, change);
      if (change.password !== undefined) f.password2 = change.password;
      const errors = Object.keys(w.errors);
      Object.assign(f, before);
      return errors;
    };
    expect(wrong({})).toEqual([]);
    // Characters for the login, bytes for the Wi-Fi: "ž" is one and two.
    expect(wrong({ password: "žžžžžžžž" })).toEqual([]);
    expect(wrong({ password: "1234567" })).toEqual(["password"]);
    expect(wrong({ ssid: "" })).toEqual(["ssid"]);
    expect(wrong({ ssid: "ž".repeat(16) })).toEqual([]);
    expect(wrong({ ssid: "ž".repeat(17) })).toEqual(["ssid"]);
    // None is an open network; 64 characters are a key, not a password.
    expect(wrong({ wifiPassword: "" })).toEqual([]);
    expect(wrong({ wifiPassword: "1234567" })).toEqual(["wifiPassword"]);
    expect(wrong({ wifiPassword: "x".repeat(63) })).toEqual([]);
    expect(wrong({ wifiPassword: "x".repeat(64) })).toEqual(["wifiPassword"]);
    expect(wrong({ wifiPassword: "aF".repeat(32) })).toEqual([]);
    expect(wrong({ timezone: "Europe/Prague" })).toEqual([]);
    expect(wrong({ timezone: "Europe Prague" })).toEqual(["timezone"]);
    expect(wrong({ hostname: "-fiber" })).toEqual(["hostname"]);
    // With the FIBER platform the serial number names it, and the field is not there.
    expect(wrong({ hostname: "-fiber", components: ["agent"] })).toEqual([]);
    expect(wrong({ country: "XX" })).toEqual(["country"]);
  });

  it("go to the FIBER without what is not chosen", async () => {
    const w = await start("fiber", [inBoot("1-1", A)]);
    // Typed in, and then another choice was made.
    Object.assign(w.form, { ssid: "Office", wifiPassword: "correct horse", mqttLan: true, mqttTls: true, minipcie: "lte" });
    write(w, { "1-1": { serial: A } });
    expect(bench.sent[0]).toMatchObject({ wifi: null, mqtt_lan: false, mqtt_tls: false, minipcie: "none", timezone: null });
    w.another();
    Object.assign(w.form, { network: "wifi", hidden: true, components: ["mosquitto"], hostname: "-", timezone: " Europe/Prague " });
    await connect(w, [inBoot("1-1", B)]);
    write(w, { "1-1": { serial: B } });
    expect(bench.sent[1]).toMatchObject({
      hostname: "fiber",
      wifi: { ssid: "Office", password: "correct horse", hidden: true },
      mqtt_lan: true,
      mqtt_tls: true,
      minipcie: "lte",
      timezone: "Europe/Prague",
    });
  });

  it("stay for another FIBER, and nothing else of the last one does", async () => {
    const w = await start("fiber", [inBoot("1-1", A), inBoot("1-2", B)]);
    w.form.password = w.form.password2 = "correct horse";
    w.choose("1-2", false);
    write(w, { "1-1": { serial: A } });
    bench.network = { fiber: { ip: "192.168.1.57", ssh: true, setup: null, platform: null } };
    await w.search();
    expect(Object.keys(w.found)).toEqual(["fiber"]);
    w.another();
    expect([w.step, w.form.password]).toEqual(["jumper", "correct horse"]);
    expect([w.jobs, w.found, w.stages, w.skipped, w.done]).toEqual([{}, {}, {}, [], []]);
    // The steps after the jumper are to be done again.
    w.go("done");
    expect(w.step).toBe("jumper");
  });
});

describe("the first start", () => {
  const at = (platform: Record<string, string> | null): Found => ({ ip: "192.168.1.57", ssh: true, setup: null, platform });

  it("is over only when the FIBER says so twice in a row", async () => {
    const w = await start("fiber", [inBoot("1-1", A)]);
    w.form.components = ["mosquitto"];
    write(w, { "1-1": { serial: A } });
    const name = "fiber-a1b2c3d4";
    const look = async (platform: Record<string, string> | null) => {
      bench.network = { [name]: at(platform) };
      await w.search();
      return w.stages[name]?.kind;
    };
    const running = { state: "running", step: "1/2", component: "base", release: "1.2.1" };
    expect(await look(null)).toBe("starting");
    expect(await look(running)).toBe("install");
    // One such answer can be a record that is just being changed.
    expect(await look({ state: "done" })).toBe("install");
    expect(await look(running)).toBe("install");
    expect(await look({ state: "done" })).toBe("install");
    expect(await look({ state: "done" })).toBe("ready");
    // Off the network for a moment: what was known of it stays, its address does not.
    bench.network = {};
    await w.search();
    expect([w.stages[name].kind, w.found]).toEqual(["ready", {}]);
  });

  it("has no stages without the FIBER platform", async () => {
    const w = await start("fiber", [inBoot("1-1", A)]);
    write(w, { "1-1": { serial: A } });
    bench.network = { fiber: at(null) };
    await w.search();
    expect([Object.keys(w.found), w.stages]).toEqual([["fiber"], {}]);
  });
});

it("tells about a newer version until its notice is closed, and again about the one after it", async () => {
  bench.release = { version: "9.0.0", url: "" };
  const w = await start("fiber", []);
  expect(w.updateNotice?.version).toBe("9.0.0");
  w.dismissUpdate();
  expect(w.updateNotice).toBeNull();
  w.update = { version: "9.0.1", url: "" };
  expect(w.updateNotice?.version).toBe("9.0.1");
});
