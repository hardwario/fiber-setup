// Verify what FIBER Setup knows of a FIBER platform image against the image itself: its unpacked
// size and checksum (catalog.rs), and that no account in it can be chosen as the login (SYSTEM_USERS in
// firstboot.rs, which says why). To run when a new release is pinned.
// Needs debugfs (e2fsprogs; on macOS from Homebrew, which leaves it off the PATH: name it in DEBUGFS).
// Usage: node scripts/check-image.mjs <unpacked image.img>
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { closeSync, createReadStream, openSync, readFileSync, readSync, statSync } from "node:fs";

const image = process.argv[2];
if (!image) {
  console.error("usage: node scripts/check-image.mjs <unpacked image.img>");
  process.exit(2);
}
const core = "crates/fiber-setup-core/src";
const problems = [];

const catalog = readFileSync(`${core}/catalog.rs`, "utf8");
const size = Number(/^\s*unpacked_size: ([\d_]+),/m.exec(catalog)?.[1].replaceAll("_", ""));
const actual = statSync(image).size;
if (size !== actual) problems.push(`catalog.rs: unpacked_size is ${size}, the image has ${actual}`);

const sha256 = /^\s*unpacked_sha256: "([0-9a-f]+)",/m.exec(catalog)?.[1];
const hash = createHash("sha256");
for await (const chunk of createReadStream(image, { highWaterMark: 4 << 20 })) hash.update(chunk);
const checksum = hash.digest("hex");
if (sha256 !== checksum) problems.push(`catalog.rs: unpacked_sha256 is ${sha256}, the image has ${checksum}`);

// The root file system is the second partition; its start is in the partition table.
const mbr = Buffer.alloc(512);
const file = openSync(image, "r");
readSync(file, mbr, 0, 512, 0);
closeSync(file);
const start = mbr.readUInt32LE(446 + 16 + 8) * 512;
const debugfs = process.env.DEBUGFS ?? "debugfs";
const passwd = execFileSync(debugfs, ["-R", "cat /etc/passwd", `${image}?offset=${start}`], {
  encoding: "utf8",
  stdio: ["ignore", "pipe", "ignore"],
});
const accounts = passwd.split("\n").map((l) => l.split(":")[0]).filter(Boolean);
if (!accounts.includes("root")) problems.push("the image's /etc/passwd could not be read");

const source = readFileSync(`${core}/firstboot.rs`, "utf8");
const list = /const SYSTEM_USERS: \[&str; \d+\] = \[([^\]]*)\]/.exec(source)?.[1] ?? "";
const known = new Set([...list.matchAll(/"([^"]+)"/g)].map((m) => m[1]));
// `pi` is the account that becomes the login; a name with another first character than a letter
// cannot be typed.
const missing = accounts.filter((name) => name !== "pi" && /^[a-z]/.test(name) && !known.has(name));
if (missing.length) problems.push(`SYSTEM_USERS (firstboot.rs, wizard.svelte.ts) lacks: ${missing.join(", ")}`);

if (problems.length) {
  console.error(problems.join("\n"));
  process.exit(1);
}
console.log(`image OK: ${actual} bytes, ${accounts.length} accounts`);
