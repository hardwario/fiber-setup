//! The first-boot settings, written into the image's FAT boot partition before it reaches the
//! eMMC: the image is changed first, then written. Same files and format as
//! Raspberry Pi Imager 2.x on Raspberry Pi OS trixie: cloud-init NoCloud `user-data`,
//! `network-config` and `meta-data`, plus `ds=nocloud;i=<id>` and the Wi-Fi country on the
//! kernel command line.
//!
//! With components of the FIBER platform chosen, two more files go onto the boot partition: the
//! first-start script `fiber-install.sh`, with the release FIBER Setup names written into it
//! ([`install_script`]), and the seed `fiber-seed.yaml` with the choice ([`platform::seed`]).
//! cloud-init starts the script as a service that tries again until it has worked: it waits for
//! the network, sets the clock forward, downloads the release's installer, checks its sha256 and
//! runs it. With the platform, the FIBER is named `fiber-<last 8 characters of the CM4 serial>`
//! from the first start ([`start_name`]).

use crate::catalog::{self, PlatformRelease};
use crate::platform::{self, MiniPcie, SEED_NAME};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::io::{Cursor, Read, Write};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The first-start script, built into the app, before the release is written into it.
const INSTALL_SCRIPT: &str = include_str!("../../../image/fiber-install.sh");
pub const INSTALL_SCRIPT_NAME: &str = "fiber-install.sh";
/// Files of earlier FIBER Setup versions that a re-personalised image must not keep.
const OLD_FILES: [&str; 1] = ["fiber-cm4-setup.sh"];
/// Where cloud-init leaves a copy of the script's log for reading over USB (jumper on BOOT).
pub const SETUP_LOG_NAME: &str = "fiber-setup.log";

/// Accounts the image already has: those of Raspberry Pi OS, then those of the FIBER platform's
/// services. The login cannot have the name of one of them: Raspberry Pi OS makes the login by
/// renaming its `pi`, and with a name that is taken it moves that account's own folder
/// (`/etc/chirpstack`, `/var/lib/mosquitto`) into `/home` instead, so the service does not start.
/// `pi` itself is free. The window has the same list (`wizard.svelte.ts`, a test compares them);
/// `scripts/check-image.mjs` checks it against an image.
const SYSTEM_USERS: [&str; 31] = [
    "root",
    "daemon",
    "bin",
    "sys",
    "sync",
    "games",
    "man",
    "lp",
    "mail",
    "news",
    "uucp",
    "proxy",
    "www-data",
    "backup",
    "list",
    "irc",
    "nobody",
    "messagebus",
    "sshd",
    "avahi",
    "polkitd",
    "systemd-network",
    "systemd-timesync",
    "dhcpcd",
    "dnsmasq",
    "mosquitto",
    "fiber-agent",
    "nodered",
    "chirpstack",
    "gatewaybridge",
    "redis",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Wifi {
    pub ssid: String,
    /// Empty for an open network. Written as it is into `network-config` on the boot partition: the
    /// FIBER needs it each time it joins the network.
    pub password: String,
    #[serde(default)]
    pub hidden: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    pub hostname: String,
    pub username: String,
    /// The FIBER's own login gets it hashed (SHA-512 crypt). With components of the FIBER platform
    /// it is on the boot partition in plain text too, for their logins ([`platform::seed`]), until
    /// the installer has read it on the first start and removed it.
    pub password: String,
    #[serde(default)]
    pub ssh_key: Option<String>,
    #[serde(default)]
    pub wifi: Option<Wifi>,
    /// Two-letter country for the Wi-Fi regulatory domain, e.g. `CZ`.
    pub country: String,
    #[serde(default)]
    pub timezone: Option<String>,
    /// The components of the FIBER platform to install on the first start (needs the internet);
    /// what they require comes along. None: a plain Raspberry Pi OS.
    #[serde(default)]
    pub components: Vec<String>,
    /// The platform's `mqtt.lan`: MQTT for the network too, on port 1884 with the login.
    #[serde(default)]
    pub mqtt_lan: bool,
    /// The platform's `mqtt.tls`: MQTT for the network over TLS, on port 8883 with the login.
    #[serde(default)]
    pub mqtt_tls: bool,
    /// The platform's `hardware.minipcie`: the card in the mini-PCIe slot.
    #[serde(default)]
    pub minipcie: MiniPcie,
}

/// Whether `name` can be a FIBER's device name: a-z, 0-9 and '-' (not at the start or end), up
/// to 63 characters.
pub fn valid_hostname(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 63
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !name.starts_with('-')
        && !name.ends_with('-')
}

impl Settings {
    /// Whether the FIBER platform is installed on the first start.
    pub fn install_fiber(&self) -> bool {
        !self.components.is_empty()
    }

    pub fn validate(&self) -> Result<()> {
        if !valid_hostname(&self.hostname) {
            bail!("the device name may use only a-z, 0-9 and '-' (not at the start or end), up to 63 characters");
        }
        let u = &self.username;
        let user_ok = !u.is_empty()
            && u.len() <= 32
            && u.bytes().next().is_some_and(|b| b.is_ascii_lowercase())
            && u.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
            && !SYSTEM_USERS.contains(&u.as_str());
        if !user_ok {
            bail!(
                "the user name may use only a-z, 0-9, '_' and '-', must start with a letter and cannot be a system account"
            );
        }
        // It opens SSH, `sudo` and the components reachable from the network (Node-RED, MQTT,
        // ChirpStack, which itself refuses fewer than 8): at least 8 characters (D25).
        if self.password.chars().count() < 8 {
            bail!("the password must have at least 8 characters");
        }
        if let Some(key) = &self.ssh_key {
            let key = key.trim();
            let known = ["ssh-", "ecdsa-", "sk-ssh-", "sk-ecdsa-"].iter().any(|p| key.starts_with(p));
            if !known || key.contains('\n') || key.split_whitespace().count() < 2 {
                bail!("the SSH key is not a public key line (it should start with ssh-ed25519 or ssh-rsa)");
            }
        }
        if self.country.len() != 2 || !self.country.bytes().all(|b| b.is_ascii_uppercase()) {
            bail!("the country must be two capital letters, e.g. CZ");
        }
        if let Some(w) = &self.wifi {
            if w.ssid.is_empty() || w.ssid.len() > 32 {
                bail!("the Wi-Fi name must have 1 to 32 characters");
            }
            let p = &w.password;
            let hex64 = p.len() == 64 && p.bytes().all(|b| b.is_ascii_hexdigit());
            if !p.is_empty() && !hex64 && !(8..=63).contains(&p.len()) {
                bail!("the Wi-Fi password must have 8 to 63 characters (or be empty for an open network)");
            }
        }
        if let Some(tz) = &self.timezone
            && (tz.is_empty() || !tz.bytes().all(|b| b.is_ascii_alphanumeric() || b"/_+-".contains(&b)))
        {
            bail!("the time zone is not valid");
        }
        platform::with_requirements(&self.components, &platform::components()?)?;
        Ok(())
    }
}

/// A YAML double-quoted string. JSON escaping is valid YAML, and it keeps quotes, backslashes and
/// non-ASCII characters in passwords and Wi-Fi names intact. A few characters that JSON leaves as
/// they are need escaping too: the YAML parsers on the FIBER (PyYAML in cloud-init, libyaml in
/// netplan) refuse DEL, the C1 controls, U+FFFE and U+FFFF, and take U+0085, U+2028 and U+2029
/// for the end of a line.
pub(crate) fn q(s: &str) -> String {
    let json = serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string());
    let mut out = String::with_capacity(json.len());
    for c in json.chars() {
        match c {
            '\u{7f}'..='\u{9f}' | '\u{2028}' | '\u{2029}' | '\u{feff}' | '\u{fffe}' | '\u{ffff}' => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

pub fn new_instance_id() -> String {
    let mut bytes = [0u8; 4];
    let _ = getrandom::fill(&mut bytes);
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    format!("fiber-setup-{secs}-{}", hex::encode(bytes))
}

/// The salt's length in bytes: 12 make the 16 characters of Base64 that SHA-512-crypt takes at
/// most. sha-crypt's own `hash_password` takes 16 bytes and writes all 22 characters into the
/// hash; `crypt` on the FIBER reads only 16 of them, gives back another string and so refuses
/// every password (seen on a FIBER, 2026-12-12).
const SALT_BYTES: usize = 12;

pub fn hash_password(password: &str) -> Result<String> {
    let mut salt = [0u8; SALT_BYTES];
    getrandom::fill(&mut salt).map_err(|e| anyhow::anyhow!("making a salt: {e}"))?;
    hash_password_with_salt(password, &salt)
}

fn hash_password_with_salt(password: &str, salt: &[u8; SALT_BYTES]) -> Result<String> {
    use sha_crypt::PasswordHasher;
    // SHA-512-crypt (`$6$`), 5000 rounds.
    let hash = sha_crypt::ShaCrypt::default()
        .hash_password_with_salt(password.as_bytes(), salt)
        .map_err(|e| anyhow::anyhow!("hashing the password: {e:?}"))?;
    Ok(hash.to_string())
}

/// The name of a FIBER with the FIBER platform: `fiber-` and the last 8 characters of its CM4
/// serial.
pub fn hub_name(cm4_serial: &str) -> Option<String> {
    let s = cm4_serial.trim().to_lowercase();
    (s.len() >= 8 && s.bytes().all(|b| b.is_ascii_hexdigit())).then(|| format!("fiber-{}", &s[s.len() - 8..]))
}

/// The name the FIBER gets. With the FIBER platform it is [`hub_name`], set by cloud-init on the
/// first start and never changed after; without it, or with no serial number, the one from the
/// settings.
pub fn start_name(settings: &Settings, cm4_serial: Option<&str>) -> String {
    match cm4_serial.and_then(hub_name) {
        Some(name) if settings.install_fiber() => name,
        _ => settings.hostname.clone(),
    }
}

pub struct Files {
    pub user_data: String,
    pub network_config: String,
    pub meta_data: String,
    /// What goes at the end of `cmdline.txt`.
    pub cmdline: String,
}

pub fn render(s: &Settings, instance_id: &str, password_hash: &str) -> Files {
    let mut u = String::new();
    u.push_str("#cloud-config\n");
    u.push_str(&format!("# Written by FIBER Setup {}.\n", crate::VERSION));
    u.push_str("manage_resolv_conf: false\n\n");
    // The name is final from the first start (the platform does not rename the FIBER), so
    // cloud-init keeps /etc/hosts in step with it, and sudo resolves it.
    u.push_str(&format!("hostname: {}\nmanage_etc_hosts: true\n", q(&s.hostname)));
    if let Some(tz) = &s.timezone {
        u.push_str(&format!("timezone: {}\n", q(tz)));
    }
    u.push_str("user:\n");
    u.push_str(&format!("  name: {}\n", q(&s.username)));
    u.push_str("  shell: /bin/bash\n  lock_passwd: false\n");
    u.push_str(&format!("  passwd: {}\n", q(password_hash)));
    u.push_str("  sudo: null\n");
    if let Some(key) = &s.ssh_key {
        u.push_str(&format!("  ssh_authorized_keys:\n    - {}\n", q(key.trim())));
    }
    u.push_str("ssh_pwauth: true\n");
    // SSH first: it is up during the long setup run and after a failure.
    u.push_str("runcmd:\n  - [ systemctl, enable, --now, ssh ]\n");
    if s.install_fiber() {
        // The script puts its service in place and starts it without waiting: the service tries
        // again after a failure, restarts the FIBER when the installation asks (Raspberry Pi OS's
        // cloud-init has no power_state module), and copies its log to the boot partition.
        u.push_str(&format!("  - [ bash, /boot/firmware/{INSTALL_SCRIPT_NAME}, --start ]\n"));
    }

    let mut n = String::new();
    n.push_str(
        "network:\n  version: 2\n  ethernets:\n    eth0:\n      dhcp4: true\n      dhcp6: true\n      optional: true\n",
    );
    if let Some(w) = &s.wifi {
        n.push_str("  wifis:\n    wlan0:\n      dhcp4: true\n");
        n.push_str(&format!("      regulatory-domain: {}\n", q(&s.country)));
        n.push_str("      access-points:\n");
        n.push_str(&format!("        {}:\n", q(&w.ssid)));
        if !w.password.is_empty() {
            n.push_str(&format!("          password: {}\n", q(&w.password)));
        }
        if w.hidden {
            n.push_str("          hidden: true\n");
        }
        if w.password.is_empty() && !w.hidden {
            // An access point needs at least one key; an open network has none.
            n.push_str("          {}\n");
        }
        n.push_str("      optional: true\n");
    }

    Files {
        user_data: u,
        network_config: n,
        meta_data: format!("instance-id: {instance_id}\n"),
        cmdline: format!("ds=nocloud;i={instance_id} cfg80211.ieee80211_regdom={}", s.country),
    }
}

/// The first-start script with the release written into it.
pub fn install_script(release: &PlatformRelease) -> String {
    INSTALL_SCRIPT
        .replace("@PLATFORM_VERSION@", release.version)
        .replace("@INSTALLER_SHA256@", release.installer_sha256)
}

/// `cmdline.txt` with our tokens at the end; an earlier `ds=` or regulatory domain is replaced,
/// so personalising an already personalised image does not stack them. With `root_grown` (the
/// partition table fills the disk already, [`crate::mbr::grow_root`]) Raspberry Pi OS's `resize`
/// goes too: the first start then neither grows the partition nor gives the disk a new ID.
pub fn patch_cmdline(old: &str, tail: &str, root_grown: bool) -> String {
    let kept: Vec<&str> = old
        .split_whitespace()
        .filter(|t| !t.starts_with("ds=") && !t.starts_with("cfg80211.ieee80211_regdom="))
        .filter(|t| !(root_grown && *t == "resize"))
        .collect();
    format!("{} {}\n", kept.join(" "), tail)
}

/// Dates the files on the boot partition by this computer's clock, in UTC. (By itself `fatfs` would
/// date them 1980, or take the time from a crate that nobody maintains any more.)
#[derive(Debug)]
struct Clock;

impl fatfs::TimeProvider for Clock {
    fn get_current_date(&self) -> fatfs::Date {
        self.get_current_date_time().date
    }

    fn get_current_date_time(&self) -> fatfs::DateTime {
        fat_time(SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default())
    }
}

/// A time since 1970 as FAT has it, which knows the years from 1980 to 2107.
fn fat_time(since_1970: Duration) -> fatfs::DateTime {
    let secs = since_1970.as_secs().clamp(315_532_800, 4_354_819_199);
    // The day in the Gregorian calendar, counted in years that begin in March: the leap day is then
    // the last of its year.
    let day = secs / 86_400 + 719_468;
    let (era, day) = (day / 146_097, day % 146_097);
    let year = (day - day / 1460 + day / 36_524 - day / 146_096) / 365;
    let day = day - (365 * year + year / 4 - year / 100);
    let month = (5 * day + 2) / 153;
    let day = day - (153 * month + 2) / 5 + 1;
    let (year, month) = if month < 10 { (year, month + 3) } else { (year + 1, month - 9) };
    fatfs::DateTime {
        date: fatfs::Date { year: (era * 400 + year) as u16, month: month as u16, day: day as u16 },
        time: fatfs::Time {
            hour: (secs / 3600 % 24) as u16,
            min: (secs / 60 % 60) as u16,
            sec: (secs % 60) as u16,
            millis: 0,
        },
    }
}

fn write_file<T: fatfs::ReadWriteSeek>(root: &fatfs::Dir<'_, T>, name: &str, data: &[u8]) -> Result<()> {
    let mut f = root.create_file(name).with_context(|| format!("creating {name} on the boot partition"))?;
    f.truncate()?;
    f.write_all(data).with_context(|| format!("writing {name} on the boot partition"))?;
    f.flush()?;
    Ok(())
}

/// Writes the settings into a copy of the boot partition and returns it with the instance id.
/// `root_grown`: see [`patch_cmdline`].
pub fn personalise(boot: Vec<u8>, s: &Settings, root_grown: bool) -> Result<(Vec<u8>, String)> {
    s.validate()?;
    let instance_id = new_instance_id();
    let files = render(s, &instance_id, &hash_password(&s.password)?);
    let mut cursor = Cursor::new(boot);
    {
        let fs = fatfs::FileSystem::new(&mut cursor, fatfs::FsOptions::new().time_provider(&Clock))
            .context("opening the image's boot partition (FAT)")?;
        {
            let root = fs.root_dir();
            let mut old = String::new();
            root.open_file("cmdline.txt")
                .and_then(|mut f| f.read_to_string(&mut old))
                .context("reading cmdline.txt from the boot partition")?;
            write_file(&root, "cmdline.txt", patch_cmdline(&old, &files.cmdline, root_grown).as_bytes())?;
            write_file(&root, "user-data", files.user_data.as_bytes())?;
            write_file(&root, "network-config", files.network_config.as_bytes())?;
            write_file(&root, "meta-data", files.meta_data.as_bytes())?;
            match platform::seed(s, &catalog::FIBER_PLATFORM)? {
                Some(seed) => {
                    write_file(&root, INSTALL_SCRIPT_NAME, install_script(&catalog::FIBER_PLATFORM).as_bytes())?;
                    write_file(&root, SEED_NAME, seed.as_bytes())?;
                }
                None => {
                    let _ = root.remove(INSTALL_SCRIPT_NAME);
                    let _ = root.remove(SEED_NAME);
                }
            }
            for name in OLD_FILES.iter().chain([&SETUP_LOG_NAME]) {
                let _ = root.remove(name);
            }
        }
        fs.unmount().context("closing the boot partition")?;
    }
    Ok((cursor.into_inner(), instance_id))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn dates_files_as_fat_has_them() {
        let at = |secs: u64| {
            let fatfs::DateTime { date: d, time: t } = fat_time(Duration::from_secs(secs));
            (d.year, d.month, d.day, t.hour, t.min, t.sec)
        };
        // `date -u -r <seconds>` on another computer: a leap day, the days around it and around a
        // new year, and a century that has one.
        assert_eq!(at(1_798_102_861), (2026, 12, 24, 9, 1, 1));
        assert_eq!(at(1_709_164_799), (2024, 2, 28, 23, 59, 59));
        assert_eq!(at(1_709_164_800), (2024, 2, 29, 0, 0, 0));
        assert_eq!(at(1_709_251_200), (2024, 3, 1, 0, 0, 0));
        assert_eq!(at(1_767_225_599), (2025, 12, 31, 23, 59, 59));
        assert_eq!(at(1_767_225_600), (2026, 1, 1, 0, 0, 0));
        assert_eq!(at(951_782_400), (2000, 2, 29, 0, 0, 0));
        // What FAT cannot say is its first or its last moment.
        assert_eq!(at(0), (1980, 1, 1, 0, 0, 0));
        assert_eq!(at(u64::MAX), (2107, 12, 31, 23, 59, 59));
    }

    pub(crate) fn sample() -> Settings {
        Settings {
            hostname: "fiber".into(),
            username: "fiber".into(),
            password: "correct horse".into(),
            ssh_key: Some("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIExample marek@laptop".into()),
            wifi: Some(Wifi { ssid: "Office \"5G\"".into(), password: "pa:ss;word\\x".into(), hidden: false }),
            country: "CZ".into(),
            timezone: Some("Europe/Prague".into()),
            components: vec!["agent".into(), "node-red".into()],
            mqtt_lan: false,
            mqtt_tls: false,
            minipcie: MiniPcie::None,
        }
    }

    #[test]
    fn validates() {
        assert!(sample().validate().is_ok());
        let mut s = sample();
        s.hostname = "Fiber".into();
        assert!(s.validate().is_err());
        let mut s = sample();
        s.password = "short".into();
        assert!(s.validate().is_err());
        s.password = "1234567".into();
        assert!(s.validate().is_err());
        // Characters, not bytes: seven of them in fourteen bytes are still too few.
        s.password = "ěščřžýá".into();
        assert!(s.validate().is_err());
        s.password = "hardwario".into();
        assert!(s.validate().is_ok());
        s.password = String::new();
        assert!(s.validate().is_err());
        let mut s = sample();
        s.country = "cz".into();
        assert!(s.validate().is_err());
        let mut s = sample();
        s.wifi = Some(Wifi { ssid: "x".into(), password: "1234567".into(), hidden: false });
        assert!(s.validate().is_err());
        let mut s = sample();
        s.ssh_key = Some("not a key".into());
        assert!(s.validate().is_err());
        for name in ["root", "www-data", "chirpstack", "fiber-agent", "nodered", "_x", "1abc"] {
            let mut s = sample();
            s.username = name.into();
            assert!(s.validate().is_err(), "{name}");
        }
        for name in ["pi", "fiber", "operator", "node-red"] {
            let mut s = sample();
            s.username = name.into();
            assert!(s.validate().is_ok(), "{name}");
        }
    }

    #[test]
    fn renders_quoted_yaml() {
        let f = render(&sample(), "fiber-setup-1-abcd", "$6$salt$hash");
        assert!(f.user_data.starts_with("#cloud-config\n"));
        assert!(f.user_data.contains("passwd: \"$6$salt$hash\""));
        assert!(f.user_data.contains("[ bash, /boot/firmware/fiber-install.sh, --start ]"));
        assert!(f.user_data.contains("manage_etc_hosts: true"));
        assert!(!f.user_data.contains("power_state"));
        assert!(f.network_config.contains("\"Office \\\"5G\\\"\":"));
        assert!(f.network_config.contains("password: \"pa:ss;word\\\\x\""));
        assert!(f.network_config.contains("regulatory-domain: \"CZ\""));
        assert_eq!(f.meta_data, "instance-id: fiber-setup-1-abcd\n");
        assert_eq!(f.cmdline, "ds=nocloud;i=fiber-setup-1-abcd cfg80211.ieee80211_regdom=CZ");
    }

    /// What the YAML parsers on the FIBER would refuse or change is written as an escape; the
    /// rest stays readable. (Checked with PyYAML 6 and libyaml 0.2.1, 2026-11-15: each of these
    /// strings comes back as it went in, as a value and as a key.)
    #[test]
    fn quotes_every_character_for_yaml() {
        assert_eq!(q("Dílna 📶"), "\"Dílna 📶\"");
        assert_eq!(q("a\"b\\c"), r#""a\"b\\c""#);
        assert_eq!(q("tab\there\nline"), r#""tab\there\nline""#);
        assert_eq!(q("bell\u{7}"), r#""bell\u0007""#);
        assert_eq!(q("del\u{7f}"), r#""del\u007f""#);
        assert_eq!(q("nel\u{85}c1\u{9f}"), r#""nel\u0085c1\u009f""#);
        assert_eq!(q("ls\u{2028}ps\u{2029}"), r#""ls\u2028ps\u2029""#);
        assert_eq!(q("bom\u{feff}"), r#""bom\ufeff""#);
        assert_eq!(q("\u{fffe}\u{ffff}"), r#""\ufffe\uffff""#);
        assert_eq!(q("nbsp\u{a0}"), "\"nbsp\u{a0}\"");
        // Nothing but what YAML calls printable is ever written, whatever goes in.
        for c in (0..=0x2100u32).chain(0xFE00..=0x1_0010).filter_map(char::from_u32) {
            let quoted = q(&format!("a{c}b"));
            let printable = |c: char| matches!(c, ' '..='~' | '\u{a0}'..='\u{2027}' | '\u{202a}'..='\u{d7ff}' | '\u{e000}'..='\u{fefe}' | '\u{ff00}'..='\u{fffd}' | '\u{10000}'..);
            assert!(quoted.chars().all(printable), "U+{:04X}: {quoted:?}", c as u32);
        }
    }

    /// The Settings page says the Ethernet cable always works: every network configuration must
    /// ask for DHCP on it, with Wi-Fi or without, and never wait for it at the start.
    #[test]
    fn ethernet_gets_its_address_by_dhcp_whatever_the_wifi() {
        let with_wifi = sample();
        let mut without = sample();
        without.wifi = None;
        let mut open_wifi = sample();
        open_wifi.wifi = Some(Wifi { ssid: "Guests".into(), password: String::new(), hidden: false });
        for s in [with_wifi, without, open_wifi] {
            let n = render(&s, "id", "h").network_config;
            assert!(
                n.contains("  ethernets:\n    eth0:\n      dhcp4: true\n      dhcp6: true\n      optional: true\n"),
                "{n}"
            );
        }
    }

    #[test]
    fn no_fiber_install_means_no_script_and_no_restart() {
        let mut s = sample();
        s.components.clear();
        s.wifi = None;
        let f = render(&s, "id", "h");
        assert!(!f.user_data.contains(INSTALL_SCRIPT_NAME));
        assert!(f.user_data.contains("manage_etc_hosts: true"));
        assert!(!f.network_config.contains("wifis"));
    }

    #[test]
    fn cmdline_replaces_old_tokens() {
        let old = "console=tty1 root=PARTUUID=abc rootwait ds=nocloud;i=old cfg80211.ieee80211_regdom=GB\n";
        assert_eq!(
            patch_cmdline(old, "ds=nocloud;i=new cfg80211.ieee80211_regdom=CZ", false),
            "console=tty1 root=PARTUUID=abc rootwait ds=nocloud;i=new cfg80211.ieee80211_regdom=CZ\n"
        );
    }

    /// `resize` goes only when the partition table fills the disk already; other words that
    /// merely contain it stay.
    #[test]
    fn cmdline_drops_resize_once_the_root_is_grown() {
        let old = "console=tty1 root=PARTUUID=abc rootwait resize nresize=1\n";
        let tail = "ds=nocloud;i=new cfg80211.ieee80211_regdom=CZ";
        assert_eq!(
            patch_cmdline(old, tail, true),
            "console=tty1 root=PARTUUID=abc rootwait nresize=1 ds=nocloud;i=new cfg80211.ieee80211_regdom=CZ\n"
        );
        assert_eq!(
            patch_cmdline(old, tail, false),
            "console=tty1 root=PARTUUID=abc rootwait resize nresize=1 ds=nocloud;i=new cfg80211.ieee80211_regdom=CZ\n"
        );
    }

    /// The script downloads the installer of the release the catalog names, checks it by the
    /// catalog's sha256, and nothing is left to fill in.
    #[test]
    fn install_script_runs_the_installer_the_catalog_names() {
        let release = catalog::FIBER_PLATFORM;
        let script = install_script(&release);
        assert!(script.contains(&format!("VERSION=\"{}\"\n", release.version)));
        assert!(script.contains(&format!("INSTALLER_SHA256=\"{}\"\n", release.installer_sha256)));
        let url = script.replace("${VERSION}", release.version);
        assert!(url.contains(&release.installer_url()), "the script's address is not the catalog's");
        for placeholder in ["@PLATFORM_VERSION@", "@INSTALLER_SHA256@"] {
            assert_eq!(INSTALL_SCRIPT.matches(placeholder).count(), 1, "{placeholder}");
            assert!(!script.contains(placeholder), "{placeholder} is left");
        }
        assert!(script.contains(r#"FIBER_NO_REBOOT=1 bash "$STATE/install.sh""#));
        assert_eq!(release.installer_sha256.len(), 64);
        assert!(release.installer_sha256.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
    }

    #[test]
    fn unknown_components_are_refused() {
        let mut s = sample();
        s.components = vec!["nodered".into()];
        assert!(s.validate().unwrap_err().to_string().contains("no component `nodered`"));
    }

    #[test]
    fn hub_name_from_serial() {
        assert_eq!(hub_name("10000000a1b2c3d4").as_deref(), Some("fiber-a1b2c3d4"));
        assert_eq!(hub_name("A1B2C3D4").as_deref(), Some("fiber-a1b2c3d4"));
        assert_eq!(hub_name("xyz"), None);
    }

    #[test]
    fn starts_under_its_final_name_with_the_fiber_software() {
        let mut s = sample();
        assert_eq!(start_name(&s, Some("10000000c787cd13")), "fiber-c787cd13");
        assert_eq!(start_name(&s, None), s.hostname);
        s.components.clear();
        assert_eq!(start_name(&s, Some("10000000c787cd13")), s.hostname);
    }

    #[test]
    fn password_hash_is_sha512_crypt_with_a_salt_of_16_characters() {
        let h = hash_password("correct horse").unwrap();
        assert!(h.starts_with("$6$rounds=5000$"), "{h}");
        assert_eq!(h.split('$').nth(3).map(str::len), Some(16), "{h}");
    }

    #[test]
    fn password_hash_is_the_one_crypt_makes_on_the_fiber() {
        // What `crypt` (libxcrypt) on a FIBER gives back for this hash and "hardwario", the same
        // string, so the password is taken; OpenSSL's `passwd -6` makes the same (2026-12-12).
        let h = hash_password_with_salt("hardwario", b"FIBER-Setup!").unwrap();
        assert_eq!(
            h,
            "$6$rounds=5000$4ZYE37J9HJ4Rp/L6$sICfQ.CqWsdJj/AkNt3tswZ.pHibRkXQxDfpsGdlJ6KmwgsisSIW3fWgjjoNrUJtFI6PlXXNvuHmoI4tGvmps1"
        );
    }
}
