//! fiber-setup-cli: the same steps as the FIBER Setup app, in a terminal.

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use fiber_setup_core::firstboot::{Settings, Wifi};
use fiber_setup_core::platform::{self, MiniPcie};
use fiber_setup_core::{Cancel, Event, access, awake, catalog, check, disk, flash, image, mbr, rpiboot, usb};
use std::env::VarError;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

#[derive(Parser)]
#[command(name = "fiber-setup-cli", version, about = "Flash a HARDWARIO FIBER (CM4) over its USB-B port")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Download (or reuse) and check the image, unpack it into the cache.
    Image {
        /// Use this .img.xz or .img instead of the FIBER platform's image.
        #[arg(long)]
        file: Option<PathBuf>,
    },
    /// FIBERs on USB (boot mode or gadget) and the disks on this computer.
    Devices,
    /// Whether the USB udev rules (on Windows: the USB driver) are installed; --install installs
    /// them (Linux asks for the password, Windows whether to trust the driver's publisher).
    Access {
        #[arg(long)]
        install: bool,
    },
    /// Start the FIBER (jumper on BOOT) over USB so that its eMMC shows as a disk on this
    /// computer, and stop there: nothing is written.
    Boot {
        /// The USB port of the FIBER in boot mode (see `devices`); found by itself when there is one.
        #[arg(long)]
        port: Option<String>,
    },
    /// Write the image with the first-boot settings to the FIBER (or, with --to-file, to a file).
    /// Passwords come from FIBER_SETUP_PASSWORD and, with --wifi-ssid, FIBER_SETUP_WIFI_PASSWORD.
    Flash(Box<FlashArgs>),
    /// Show the first-boot files on an image file or a FIBER's eMMC (jumper on BOOT, once it shows as a disk).
    Inspect { path: PathBuf },
    /// Look for <hostname>.local on this network, and ask it how far its first start is.
    Find {
        #[arg(default_value = "fiber")]
        hostname: String,
    },
    /// The release of the FIBER platform a new FIBER installs, and its components.
    Components,
}

#[derive(clap::Args)]
struct FlashArgs {
    #[arg(long)]
    file: Option<PathBuf>,
    /// Device name. With the FIBER platform, a FIBER written over USB is named fiber-<serial> instead.
    #[arg(long, default_value = "fiber")]
    hostname: String,
    #[arg(long, default_value = "fiber")]
    user: String,
    /// A public key file to log in with (e.g. ~/.ssh/id_ed25519.pub).
    #[arg(long)]
    ssh_key: Option<PathBuf>,
    /// The Wi-Fi to join; its password comes from FIBER_SETUP_WIFI_PASSWORD.
    #[arg(long)]
    wifi_ssid: Option<String>,
    /// The Wi-Fi has no password.
    #[arg(long, requires = "wifi_ssid")]
    wifi_open: bool,
    #[arg(long)]
    wifi_hidden: bool,
    /// Wi-Fi country, two letters.
    #[arg(long, default_value = "CZ")]
    country: String,
    #[arg(long)]
    timezone: Option<String>,
    /// The components of the FIBER platform to turn on at the first start, with what they
    /// require (see `components`); `none` to turn none on. Default: agent,node-red.
    #[arg(long, value_delimiter = ',')]
    components: Option<Vec<String>>,
    /// MQTT for the network too, on port 1884 with the login (the platform's mqtt.lan).
    #[arg(long)]
    mqtt_lan: bool,
    /// MQTT for the network over TLS, on port 8883 with the login (the platform's mqtt.tls). A
    /// client trusts the FIBER's /etc/fiber/mqtt-ca.crt and connects by its name.
    #[arg(long)]
    mqtt_tls: bool,
    /// The card in the mini-PCIe slot.
    #[arg(long, value_enum, default_value = "none")]
    minipcie: Card,
    /// The USB port of the FIBER in boot mode (see `devices`); found by itself when there is one.
    #[arg(long)]
    port: Option<String>,
    /// Write into this file instead of a FIBER. The file then holds the passwords in plain text.
    #[arg(long)]
    to_file: Option<PathBuf>,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum Card {
    None,
    Lte,
    Rak5146,
}

fn print_event(e: Event) {
    match e {
        Event::Phase { phase } => eprintln!("== {phase:?}"),
        Event::Progress { phase, done, total } => {
            let pct = (done * 100).checked_div(total).unwrap_or(100);
            eprint!("\r   {phase:?} {pct:3}% ({} / {} MB)   ", done >> 20, total >> 20);
            if done >= total {
                eprintln!();
            }
        }
        Event::Log { line } => eprintln!("   {line}"),
    }
}

fn prepared(file: Option<&Path>, cancel: &Cancel) -> Result<image::Prepared> {
    let cache = image::cache_dir();
    match file {
        Some(f) => image::prepare_local(&cache, f, &print_event, cancel),
        None => image::prepare_official(&cache, &catalog::FIBER_IMAGE, &print_event, cancel),
    }
}

fn main() {
    if let Err(e) = run() {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    let cancel = Cancel::new();
    match cli.cmd {
        Cmd::Image { file } => {
            let _awake = awake::stay_awake();
            let p = prepared(file.as_deref(), &cancel)?;
            println!("{}", serde_json::to_string_pretty(&p)?);
        }
        Cmd::Devices => {
            for b in usb::boards() {
                println!("usb  {:<10} {:?} 0a5c:{} {}", b.port, b.kind, b.product_id, b.serial.unwrap_or_default());
            }
            for d in disk::list()? {
                println!(
                    "disk {:<10} {:>7.1} GB  {} {}  port={} {}",
                    d.path,
                    d.size as f64 / 1e9,
                    d.vendor.as_deref().unwrap_or("-"),
                    d.model.as_deref().unwrap_or("-"),
                    d.usb_port.as_deref().unwrap_or("-"),
                    if d.looks_like_cm4_emmc() { "<- FIBER eMMC" } else { "" }
                );
            }
        }
        Cmd::Access { install } => {
            if install {
                access::install(rpiboot::find_tools(&beside_program()).as_ref())?;
            }
            println!("{}", serde_json::to_string_pretty(&access::status())?);
        }
        Cmd::Boot { port } => {
            let emmc = flash::start_gadget(&tools()?, &boot_port(port)?, 1, &print_event, &cancel)?;
            println!("{}", serde_json::to_string_pretty(&emmc)?);
        }
        Cmd::Flash(a) => flash_cmd(*a, &cancel)?,
        Cmd::Inspect { path } => inspect(&path)?,
        Cmd::Find { hostname } => match check::find(&hostname, true) {
            Some(f) => {
                println!("{hostname}.local = {} (SSH {})", f.ip, if f.ssh { "open" } else { "closed" });
                for (name, records) in [("first start", &f.setup), ("platform", &f.platform)] {
                    let text = records
                        .as_ref()
                        .map(|r| r.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(" "));
                    println!("{name}: {}", text.as_deref().unwrap_or("(no record)"));
                }
            }
            None => bail!("{hostname}.local not found on this network"),
        },
        Cmd::Components => {
            let offer = platform::offer()?;
            println!("FIBER platform {} ({})", offer.release.version, offer.release.installer_url());
            for c in &offer.components {
                let requires = if c.requires.is_empty() {
                    String::new()
                } else {
                    format!(" (requires {})", c.requires.join(", "))
                };
                let default = if offer.default.contains(&c.id) { "*" } else { " " };
                println!("{default} {:<11} {}{requires}", c.id, c.title);
            }
            println!("* installed when --components is not given");
        }
    }
    Ok(())
}

/// The `usbboot` folder beside this program, as a release's archive has it.
fn beside_program() -> Vec<PathBuf> {
    std::env::current_exe().ok().and_then(|e| e.parent().map(|p| p.join("usbboot"))).into_iter().collect()
}

/// The gadget's files, which a FIBER is started with over USB.
fn tools() -> Result<rpiboot::Tools> {
    rpiboot::find_tools(&beside_program()).context(
        "the gadget's files (mass-storage-gadget64) are not found; keep the usbboot folder beside fiber-setup-cli, or set FIBER_SETUP_USBBOOT to the folder they are in",
    )
}

/// The USB port to work on: the one given, or that of the only board in boot mode.
fn boot_port(port: Option<String>) -> Result<String> {
    if let Some(port) = port {
        return Ok(port);
    }
    let boot: Vec<_> = usb::boards().into_iter().filter(|b| b.kind == usb::BoardKind::Boot).collect();
    match boot.as_slice() {
        [one] => Ok(one.port.clone()),
        [] => bail!("no FIBER in boot mode on USB (jumper on BOOT, power, USB-B cable, RESET)"),
        _ => bail!("several boards in boot mode; choose one with --port (see `devices`)"),
    }
}

/// The Wi-Fi password, or none for an open network. One that is missing is an error: a FIBER set up
/// without it could not join its network, and would join any open one of the same name.
fn wifi_password(open: bool, var: Result<String, VarError>) -> Result<String> {
    const VAR: &str = "FIBER_SETUP_WIFI_PASSWORD";
    let password = match var {
        Ok(p) => p,
        Err(VarError::NotPresent) => String::new(),
        Err(e) => return Err(e).context(VAR),
    };
    match (password.is_empty(), open) {
        (true, false) => bail!("set {VAR} to the Wi-Fi password, or add --wifi-open for a network without one"),
        (false, true) => bail!("{VAR} is set, but --wifi-open says that the network has no password"),
        _ => Ok(password),
    }
}

/// What a file made with --to-file gives away, if anything.
fn plain_passwords(s: &Settings) -> Option<&'static str> {
    // As on a FIBER before its first start; without components the login is there only hashed.
    match (s.install_fiber(), s.wifi.as_ref().is_some_and(|w| !w.password.is_empty())) {
        (true, true) => Some("the login password and the Wi-Fi password"),
        (true, false) => Some("the login password"),
        (false, true) => Some("the Wi-Fi password"),
        (false, false) => None,
    }
}

fn flash_cmd(a: FlashArgs, cancel: &Cancel) -> Result<()> {
    let password = std::env::var("FIBER_SETUP_PASSWORD").context("set FIBER_SETUP_PASSWORD to the login password")?;
    let ssh_key = match &a.ssh_key {
        Some(p) => {
            Some(std::fs::read_to_string(p).with_context(|| format!("reading {}", p.display()))?.trim().to_string())
        }
        None => None,
    };
    let wifi = match a.wifi_ssid {
        Some(ssid) => Some(Wifi {
            ssid,
            password: wifi_password(a.wifi_open, std::env::var("FIBER_SETUP_WIFI_PASSWORD"))?,
            hidden: a.wifi_hidden,
        }),
        None => None,
    };
    let settings = Settings {
        hostname: a.hostname,
        username: a.user,
        password,
        ssh_key,
        wifi,
        country: a.country.to_uppercase(),
        timezone: a.timezone,
        components: match a.components {
            None => platform::DEFAULT_CHOICE.map(String::from).to_vec(),
            Some(list) if list.iter().any(|c| c == "none") => Vec::new(),
            Some(list) => list.into_iter().map(|c| c.trim().to_string()).filter(|c| !c.is_empty()).collect(),
        },
        mqtt_lan: a.mqtt_lan,
        mqtt_tls: a.mqtt_tls,
        minipcie: match a.minipcie {
            Card::None => MiniPcie::None,
            Card::Lte => MiniPcie::Lte,
            Card::Rak5146 => MiniPcie::Rak5146,
        },
    };
    settings.validate()?;
    let _awake = awake::stay_awake();
    let image = prepared(a.file.as_deref(), cancel)?;
    let report = if let Some(out) = a.to_file {
        let report = flash::run_to_file(&image, &settings, &out, &print_event, cancel)?;
        if let Some(passwords) = plain_passwords(&settings) {
            eprintln!(
                "warning: {} holds {passwords} in plain text; keep it to yourself and delete it when it is written",
                out.display()
            );
        }
        report
    } else {
        flash::run(&tools()?, &image, &settings, &boot_port(a.port)?, &print_event, cancel)?
    };
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

/// Prints the first-boot files from the boot partition of an image file or an eMMC.
fn inspect(path: &Path) -> Result<()> {
    let part = mbr::boot_partition(path)?;
    let mut f = std::fs::File::open(path)?;
    f.seek(SeekFrom::Start(part.start))?;
    let mut bytes = vec![0u8; part.size as usize];
    f.read_exact(&mut bytes)?;
    let mut cursor = std::io::Cursor::new(bytes);
    let fs = fatfs::FileSystem::new(&mut cursor, fatfs::FsOptions::new()).context("opening the boot partition")?;
    let root = fs.root_dir();
    for name in ["cmdline.txt", "meta-data", "network-config", "user-data", "fiber-setup.log"] {
        let mut text = String::new();
        match root.open_file(name).and_then(|mut file| file.read_to_string(&mut text)) {
            Ok(_) => {
                let shown = if name == "network-config" { mask_passwords(&text) } else { text };
                println!("----- {name}\n{}", shown.trim_end());
            }
            Err(_) => println!("----- {name}: (none)"),
        }
    }
    let script = root.open_file(fiber_setup_core::firstboot::INSTALL_SCRIPT_NAME).is_ok();
    println!(
        "----- {}: {}",
        fiber_setup_core::firstboot::INSTALL_SCRIPT_NAME,
        if script { "present" } else { "(none)" }
    );
    Ok(())
}

/// The Wi-Fi password stays off the screen.
fn mask_passwords(text: &str) -> String {
    text.lines()
        .map(|l| match l.find("password:") {
            Some(i) => format!("{}password: \"********\"", &l[..i]),
            None => l.to_string(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flash_args(args: &[&str]) -> Result<FlashArgs, String> {
        let all = ["fiber-setup-cli", "flash"].iter().chain(args);
        match Cli::try_parse_from(all).map_err(|e| e.to_string())?.cmd {
            Cmd::Flash(a) => Ok(*a),
            _ => Err("not a flash".into()),
        }
    }

    /// A misspelled variable once gave a FIBER an open network instead of an error.
    #[test]
    fn a_missing_wifi_password_is_an_error_unless_the_network_is_open() {
        let missing = || Err(VarError::NotPresent);
        for var in [missing(), Ok(String::new())] {
            let error = wifi_password(false, var).unwrap_err().to_string();
            assert!(error.contains("FIBER_SETUP_WIFI_PASSWORD") && error.contains("--wifi-open"), "{error}");
        }
        assert_eq!(wifi_password(false, Ok("correct horse".into())).unwrap(), "correct horse");
        assert_eq!(wifi_password(true, missing()).unwrap(), "");
        assert_eq!(wifi_password(true, Ok(String::new())).unwrap(), "");
        // One of the two is a mistake, and which one is not for the program to say.
        assert!(wifi_password(true, Ok("correct horse".into())).is_err());
        assert!(wifi_password(false, Err(VarError::NotUnicode("x".into()))).is_err());
    }

    #[test]
    fn an_open_wifi_has_a_name() {
        assert!(flash_args(&["--wifi-ssid", "Cafe", "--wifi-open"]).unwrap().wifi_open);
        assert!(!flash_args(&["--wifi-ssid", "Office"]).unwrap().wifi_open);
        let error = flash_args(&["--wifi-open"]).err().unwrap();
        assert!(error.contains("--wifi-ssid"), "{error}");
    }

    #[test]
    fn tells_which_passwords_a_file_gives_away() {
        let wifi = |password: &str| Some(Wifi { ssid: "Office".into(), password: password.into(), hidden: false });
        let told = |components: &[&str], wifi: Option<Wifi>| {
            plain_passwords(&Settings {
                hostname: "fiber".into(),
                username: "fiber".into(),
                password: "correct horse".into(),
                ssh_key: None,
                wifi,
                country: "CZ".into(),
                timezone: None,
                components: components.iter().map(|c| c.to_string()).collect(),
                mqtt_lan: false,
                mqtt_tls: false,
                minipcie: MiniPcie::None,
            })
        };
        assert_eq!(told(&["agent"], wifi("battery staple")), Some("the login password and the Wi-Fi password"));
        assert_eq!(told(&["agent"], wifi("")), Some("the login password"));
        assert_eq!(told(&[], wifi("battery staple")), Some("the Wi-Fi password"));
        assert_eq!(told(&[], None), None);
    }
}
