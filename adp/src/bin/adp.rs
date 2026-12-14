//! Arke Drive Pool user CLI.
use adp::{api, engine::Engine, google::Google, ipc::call, model::*, provider::Lab, security};
use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, Subcommand};
use serde_json::{Value, json};
use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
    time::Duration,
};

#[derive(Parser)]
#[command(
    version,
    about = "Arke Drive Pool · Windows user-session Google Drive storage",
    after_help = "WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos\nhttps://github.com/winfsp/winfsp"
)]
struct Cli {
    /// Emit machine-readable compact JSON.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    cmd: Cmd,
}
#[derive(Subcommand)]
enum Cmd {
    /// Start the installed package's uninstaller and release the executable.
    Uninstall {
        #[arg(long)]
        wait_pid: u32,
    },
    /// Clone and verify a stopped desktop profile, then park its old config.
    PrepareService {
        #[arg(long)]
        from: PathBuf,
        #[arg(long)]
        drive: Option<char>,
        #[arg(long)]
        cache: Option<PathBuf>,
        #[arg(long)]
        lab: bool,
    },
    /// Create the local profile. No Google data is accessed.
    Init {
        #[arg(long, default_value = "G")]
        drive: char,
        #[arg(long)]
        cache: Option<PathBuf>,
        #[arg(long)]
        pool: Option<String>,
        /// Local test accounts (requires ADP_HOME).
        #[arg(long,value_parser=clap::value_parser!(u8).range(2..=4))]
        lab: Option<u8>,
    },
    Cache {
        #[command(subcommand)]
        action: Cache,
    },
    Client {
        #[command(subcommand)]
        action: Client,
    },
    Account {
        #[command(subcommand)]
        action: AccountCommand,
    },
    Pool {
        #[command(subcommand)]
        action: Pool,
    },
    Mount {
        letter: Option<String>,
        #[arg(long)]
        headless: bool,
    },
    /// Watch the service volume and apply this user's Explorer label and icon.
    Shell {
        #[arg(long)]
        once: bool,
        #[arg(long)]
        restore: bool,
    },
    Unmount,
    Status,
    Doctor,
    /// Check a pool index without starting the daemon or changing its format.
    IndexInfo {
        #[arg(long)]
        file: PathBuf,
    },
    RebuildIndex,
    /// Save and check a private point-in-time copy of the SQLite index and journal.
    BackupIndex,
    List {
        path: String,
    },
    Info {
        path: String,
    },
    Pin {
        path: String,
    },
    Release {
        path: String,
    },
    Sync {
        path: Option<String>,
    },
    Search {
        query: String,
        #[arg(long, default_value_t = 200)]
        limit: u32,
    },
    Migrate {
        path: String,
        #[arg(long)]
        account: String,
        #[arg(long)]
        trash_source: bool,
    },
    Import {
        source: PathBuf,
        path: String,
    },
    Copy {
        path: String,
        to: String,
    },
    Transfer {
        #[command(subcommand)]
        action: Transfer,
    },
    Trash {
        #[command(subcommand)]
        action: Trash,
    },
    Resolve {
        path: String,
    },
    /// Save a pool file to a new local file, also usable in headless mode.
    Download {
        path: String,
        #[arg(long)]
        to: PathBuf,
    },
    Revisions {
        path: String,
    },
    Revision {
        path: String,
        revision: String,
        #[arg(long)]
        to: PathBuf,
    },
    Export {
        path: String,
        #[arg(long)]
        format: String,
        #[arg(long)]
        to: PathBuf,
    },
    Snapshot {
        #[command(subcommand)]
        action: Snapshot,
    },
    /// Call any public ADP v2 method with JSON parameters.
    Call {
        method: String,
        #[arg(default_value = "{}")]
        params: String,
    },
}
#[derive(Subcommand)]
enum Cache {
    Stats,
    Clean,
    Move { directory: PathBuf },
}
#[derive(Subcommand)]
enum Client {
    Import {
        file: PathBuf,
    },
    /// Prepare full consent for a desktop account before stopping the old disk.
    Prepare {
        #[arg(long)]
        from: PathBuf,
        #[arg(long)]
        alias: String,
        #[arg(long)]
        no_browser: bool,
    },
    /// Verify staged credentials for every member or discard only the staged copies.
    CheckPrepared {
        #[arg(long)]
        from: PathBuf,
        #[arg(long)]
        discard: bool,
    },
    /// One-time protected transfer from a stopped v1 desktop profile to its service copy.
    Transfer {
        #[arg(long)]
        from: PathBuf,
        #[arg(long)]
        prepared: bool,
    },
    /// Isolated Windows service credential lifecycle self-test.
    LabCheck,
}
#[derive(Subcommand)]
enum AccountCommand {
    Add {
        #[arg(long)]
        alias: Option<String>,
        #[arg(long)]
        primary: bool,
        #[arg(long)]
        no_browser: bool,
    },
    List,
    Pause {
        alias: String,
    },
    Drain {
        alias: String,
    },
    Resume {
        alias: String,
    },
    Readonly {
        alias: String,
    },
}
#[derive(Subcommand)]
enum Pool {
    Usage,
    /// Export only pool topology, preferred placement and snapshot checksums.
    Export {
        #[arg(long)]
        to: PathBuf,
    },
    /// Compare a rebuilt index with a topology manifest. Write local preferences only on --apply.
    Reconcile {
        #[arg(long)]
        from: PathBuf,
        #[arg(long)]
        apply: bool,
    },
    Bind {
        path: String,
        #[arg(long)]
        account: String,
    },
    Online,
    Offline,
}
#[derive(Subcommand)]
enum Transfer {
    List,
    Retry {
        path: Option<String>,
        #[arg(long)]
        failed: bool,
    },
}
#[derive(Subcommand)]
enum Trash {
    List,
    Restore { id: String },
}
#[derive(Subcommand)]
enum Snapshot {
    Create {
        source: PathBuf,
        /// Add a normally ignored relative file. Repeat for more files.
        #[arg(long)]
        include: Vec<String>,
    },
    /// Export working files without Git history.
    Export {
        id: String,
        #[arg(long)]
        to: PathBuf,
    },
    /// Compare two stored snapshot IDs.
    Diff {
        left: String,
        right: String,
    },
    Restore {
        id: String,
        #[arg(long)]
        to: PathBuf,
    },
    Compare {
        source: PathBuf,
        to: PathBuf,
    },
    List,
}

fn start(home: &Path, letter: Option<String>, headless: bool) -> Result<Value> {
    let cfg = api::config(home)?;
    if let Some(letter) = letter {
        ensure!(
            letter
                .trim_end_matches([':', '\\', '/'])
                .eq_ignore_ascii_case(&cfg.letter.to_string()),
            "profile is configured for {}:",
            cfg.letter
        );
    }
    if let Ok(s) = call(home, "pool.status", &Value::Null) {
        if !headless && s["mounted"] == false {
            return call(home, "mount.start", &json!({}));
        }
        return Ok(s);
    }
    ensure!(
        !home.join("service.json").exists(),
        "Windows service unreachable. Start ArkeDrivePool in Services."
    );
    if home.join("runtime.json").exists() && arke_adp_client::runtime(home).is_err() {
        bail!("different daemon version: close the previous version first")
    }
    let out = OpenOptions::new()
        .create(true)
        .append(true)
        .open(home.join("daemon.log"))?;
    let mut cmd = Command::new(std::env::current_exe()?.with_file_name("adpd.exe"));
    cmd.creation_flags(0x08000000)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(out));
    if headless {
        cmd.arg("--headless");
    }
    // PowerShell captures stdout and stderr via inheritable pipe handles. A detached
    // daemon inheriting either original handle prevents the CLI pipeline from reaching EOF.
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
    for handle in [
        io::stdout().as_raw_handle(),
        io::stderr().as_raw_handle(),
        io::stdin().as_raw_handle(),
    ] {
        if !handle.is_null() {
            // SAFETY: these are this short-lived CLI's own handles; no handle is closed.
            unsafe {
                SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
    let mut proc = cmd.spawn()?;
    for _ in 0..200 {
        if let Some(status) = proc.try_wait()? {
            bail!(
                "adpd exited ({status}). See {}",
                home.join("daemon.log").display()
            )
        }
        if home.join("runtime.json").is_file()
            && let Ok(v) = call(home, "pool.status", &Value::Null)
        {
            return Ok(v);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    bail!(
        "startup still pending. See {}",
        home.join("daemon.log").display()
    )
}
fn restrict(path: &Path) -> Result<()> {
    fs::create_dir_all(path)?;
    security::restrict(path, None)
}
fn init(
    home: &Path,
    drive: char,
    cache: Option<PathBuf>,
    pool: Option<String>,
    lab: Option<u8>,
) -> Result<Value> {
    ensure!(!home.join("config.toml").exists(), "already initialized");
    if lab.is_some() {
        ensure!(
            std::env::var_os("ADP_HOME").is_some(),
            "use a separate ADP_HOME for lab testing"
        );
    }
    let mut cfg = Config {
        letter: drive.to_ascii_uppercase(),
        ..Config::default()
    };
    if let Some(pool) = pool {
        cfg.pool = uuid::Uuid::parse_str(&pool)?.to_string();
    }
    if let Some(cache) = cache {
        cfg.cache = std::path::absolute(cache)?.join(&cfg.pool);
    }
    if lab.is_some() {
        cfg.demo = true;
        cfg.min_free = 0;
        cfg.settle_ms = 250;
        cfg.cache = home.join("lab-cache");
    }
    cfg.validate()?;
    ensure!(
        home.is_absolute() && (!home.exists() || home.read_dir()?.next().is_none()),
        "choose a new or empty ADP_HOME"
    );
    ensure!(
        !cfg.cache.exists() || cfg.cache.read_dir()?.next().is_none(),
        "use a new empty cache"
    );
    restrict(home)?;
    restrict(&cfg.cache)?;
    api::init(home, &cfg)?;
    if let Some(count) = lab {
        let drive = Arc::new(Lab::new(home)?);
        let pool = Engine::open(home, cfg.clone(), drive.clone())?;
        for i in 0..count {
            let alias = ((b'A' + i) as char).to_string();
            drive.set_limit(
                &alias,
                if i == 0 {
                    5 * 1024 * GIB
                } else {
                    (5 + i as u64) * GIB
                },
            )?;
            pool.register(&alias, &alias, i == 0)?;
            pool.sync_account(&alias, true)?;
        }
    }
    Ok(
        json!({"profile":home,"cache":cfg.cache,"volume":cfg.letter,"pool":cfg.pool,"demo":cfg.demo}),
    )
}
fn show_login(url: &str, no_browser: bool) -> Result<()> {
    if no_browser {
        writeln!(io::stderr(), "{url}")?;
    } else {
        Command::new("rundll32.exe")
            .args(["url.dll,FileProtocolHandler", url])
            .spawn()?;
    }
    Ok(())
}
fn run(cmd: Cmd) -> Result<Value> {
    let home = data_home();
    let rpc = |method: &str, args: Value| call(&home, method, &args);
    let simple = |method: &str| rpc(method, json!({}));
    let file = |method: &str, path: String| rpc(method, json!({"path":path}));
    let named = |method: &str, alias: String| rpc(method, json!({"alias":alias}));
    match cmd {
        Cmd::Uninstall { wait_pid } => {
            let script = std::env::current_exe()?.with_file_name("Uninstall.ps1");
            ensure!(script.is_file(), "Missing package uninstaller");
            Command::new("pwsh.exe")
                .args(["-NoProfile", "-WindowStyle", "Hidden", "-File"])
                .arg(script)
                .arg("-WaitPid")
                .arg(wait_pid.to_string())
                .current_dir(std::env::temp_dir())
                .creation_flags(0x0800_0000)
                .spawn()?;
            Ok(json!({"started":true}))
        }
        Cmd::PrepareService {
            from,
            drive,
            cache,
            lab,
        } => adp::migration::prepare(&home, &from, drive, cache, lab),
        Cmd::Init {
            drive,
            cache,
            pool,
            lab,
        } => init(&home, drive, cache, pool, lab),
        Cmd::Mount { letter, headless } => start(&home, letter, headless),
        Cmd::Shell { once, restore } => {
            adp::shell::watch(&home, once, restore)?;
            Ok(json!({"ok":true}))
        }
        Cmd::Unmount => simple("mount.stop"),
        Cmd::Status => simple("pool.status"),
        Cmd::Doctor => simple("doctor"),
        Cmd::IndexInfo { file } => {
            let schema = adp::db::inspect_schema(&file)?;
            Ok(
                json!({"schema":schema,"maximum":adp::db::SCHEMA,"compatible":schema<=adp::db::SCHEMA}),
            )
        }
        Cmd::Cache { action } => match action {
            Cache::Stats => simple("cache.stats"),
            Cache::Clean => simple("cache.clean"),
            Cache::Move { directory } => {
                let cfg = api::config(&home)?;
                let base = std::path::absolute(directory)?;
                let dest = base.join(&cfg.pool);
                adp::cache_move::validate_destination(&dest, &cfg)?;
                if home.join("service.json").exists() {
                    let record: Value =
                        serde_json::from_slice(&fs::read(home.join("service.json"))?)?;
                    ensure!(
                        record["owner"] == security::sid()?,
                        "requires the pool owner"
                    );
                    if !dest.exists() {
                        fs::create_dir_all(&base)?;
                        fs::create_dir(&dest)?;
                        security::restrict(&dest, record["service_sid"].as_str())?;
                        fs::write(dest.join(".adp-ready"), &cfg.pool)?;
                    }
                }
                rpc(
                    "cache.relocate",
                    json!({"path":base,"revision":cfg.revision}),
                )
            }
        },
        Cmd::RebuildIndex => simple("pool.rebuild"),
        Cmd::BackupIndex => {
            let mut result = simple("index.backup")?;
            if !home.join("validation.id").try_exists()? && adp::bindings::has_journal(&home)? {
                result["application_backup"] =
                    adp::bindings::command(&home, "binding.backup", &json!({}))?;
            }
            Ok(result)
        }
        Cmd::Client {
            action: Client::Import { file },
        } => {
            ensure!(!api::config(&home)?.demo, "lab credentials are simulated");
            if home.join("service.json").exists() {
                let g = Google::new(&adp::auth::desktop_home()?)?;
                g.auth.import(&file)?;
                g.auth.provision(&home, None)?;
            } else {
                Google::new(&home)?.auth.import(&file)?;
            }
            Ok(json!({"imported":true}))
        }
        Cmd::Client {
            action:
                Client::Prepare {
                    from,
                    alias,
                    no_browser,
                },
        } => {
            Google::new(&from)?
                .auth
                .prepare_grant(&from, &alias, |url| show_login(url, no_browser))?;
            Ok(json!({"prepared":true,"alias":alias}))
        }
        Cmd::Client {
            action: Client::CheckPrepared { from, discard },
        } => {
            let count = Google::new(&from)?.auth.check_prepared(&from, discard)?;
            Ok(json!({"accounts":count,"discarded":discard,"ready":!discard}))
        }
        Cmd::Client {
            action: Client::Transfer { from, prepared },
        } => {
            Google::new(&from)?.auth.migrate(&from, &home, prepared)?;
            Ok(json!({"transferred":true}))
        }
        Cmd::Client {
            action: Client::LabCheck,
        } => {
            ensure!(
                api::config(&home)?.demo,
                "test is only available in lab mode"
            );
            adp::vault::send(&home, b"ADP lab roundtrip".to_vec())?;
            Ok(json!({"transferred":true}))
        }
        Cmd::Account { action } => match action {
            AccountCommand::Add {
                alias,
                primary,
                no_browser,
            } => {
                if let Some(key) = &alias {
                    adp::index::check_alias(key)?;
                }
                ensure!(!api::config(&home)?.demo, "lab credentials are simulated");
                let service = home.join("service.json").exists();
                let from = if service {
                    adp::auth::desktop_home()?
                } else {
                    home.clone()
                };
                let g = Google::new(&from)?;
                if call(&home, "pool.status", &Value::Null).is_err() {
                    start(&home, None, false)?;
                }
                let (sub, token) = g.auth.login(|url| show_login(url, no_browser))?;
                let alias = if let Some(key) = alias {
                    key
                } else {
                    rpc("account.key", json!({"sub":sub}))?["alias"]
                        .as_str()
                        .context("missing account key")?
                        .to_owned()
                };
                let args = json!({"alias":alias,"primary":primary,"sub":sub});
                rpc("account.check", args.clone())?;
                if service {
                    g.auth.provision(&home, Some((&alias, sub, token)))?;
                } else {
                    g.auth.store(&alias, sub, token)?;
                }
                rpc("account.add", args)
            }
            AccountCommand::List => simple("account.list"),
            AccountCommand::Pause { alias } => named("account.pause", alias),
            AccountCommand::Resume { alias } => named("account.resume", alias),
            AccountCommand::Drain { alias } => named("account.drain", alias),
            AccountCommand::Readonly { alias } => named("account.readonly", alias),
        },
        Cmd::Pool { action } => match action {
            Pool::Usage => simple("pool.usage"),
            Pool::Export { to } => rpc("pool.export", json!({"to":std::path::absolute(to)?})),
            Pool::Reconcile { from, apply } => rpc(
                "pool.reconcile",
                json!({"from":std::path::absolute(from)?,"apply":apply}),
            ),
            Pool::Online => rpc("pool.online", json!({"online":true})),
            Pool::Offline => rpc("pool.online", json!({"online":false})),
            Pool::Bind { path, account } => {
                rpc("directory.bind", json!({"path":path,"alias":account}))
            }
        },
        Cmd::List { path } => file("directory.list", path),
        Cmd::Info { path } => file("file.status", path),
        Cmd::Pin { path } => file("file.pin", path),
        Cmd::Release { path } => file("file.release", path),
        Cmd::Sync { path } => match path {
            Some(p) => file("file.sync", p),
            None => simple("pool.refresh"),
        },
        Cmd::Search { query, limit } => rpc("search.query", json!({"query":query,"limit":limit})),
        Cmd::Migrate {
            path,
            account,
            trash_source,
        } => rpc(
            "file.migrate",
            json!({"path":path,"alias":account,"trash_source":trash_source}),
        ),
        Cmd::Import { source, path } => rpc(
            "file.import",
            json!({"source":std::path::absolute(source)?,"path":path}),
        ),
        Cmd::Copy { path, to } => rpc("file.copy", json!({"path":path,"to":to})),
        Cmd::Transfer { action } => match action {
            Transfer::List => simple("transfer.list"),
            Transfer::Retry { path, failed } => {
                ensure!(path.is_some() || failed, "specify path or --failed");
                rpc("transfer.retry", json!({"path":path,"failed":failed}))
            }
        },
        Cmd::Trash { action } => match action {
            Trash::List => simple("trash.list"),
            Trash::Restore { id } => rpc("trash.restore", json!({"id":id})),
        },
        Cmd::Resolve { path } => file("conflict.resolve", path),
        Cmd::Download { path, to } => rpc(
            "file.download",
            json!({"path":path,"to":std::path::absolute(to)?}),
        ),
        Cmd::Revisions { path } => file("file.revisions", path),
        Cmd::Revision { path, revision, to } => rpc(
            "file.revision",
            json!({"path":path,"revision":revision,"to":std::path::absolute(to)?}),
        ),
        Cmd::Export { path, format, to } => rpc(
            "file.export",
            json!({"path":path,"format":format,"to":std::path::absolute(to)?}),
        ),
        Cmd::Snapshot { action } => match action {
            Snapshot::Create { source, include } => rpc(
                "snapshot.create",
                json!({"source":std::path::absolute(source)?,"include":include}),
            ),
            Snapshot::Export { id, to } => rpc(
                "snapshot.export",
                json!({"id":id,"to":std::path::absolute(to)?}),
            ),
            Snapshot::Diff { left, right } => {
                rpc("snapshot.diff", json!({"left":left,"right":right}))
            }
            Snapshot::Restore { id, to } => rpc(
                "snapshot.restore",
                json!({"id":id,"to":std::path::absolute(to)?}),
            ),
            Snapshot::Compare { source, to } => rpc(
                "snapshot.compare",
                json!({"source":std::path::absolute(source)?,"to":std::path::absolute(to)?}),
            ),
            Snapshot::List => simple("snapshot.list"),
        },
        Cmd::Call { method, params } if method.starts_with("binding.") => {
            let mut value: Value = if params == "-" {
                serde_json::from_reader(std::io::stdin().lock())?
            } else {
                serde_json::from_str(&params)?
            };
            ensure!(
                params == "-" || value.get("passphrase").is_none(),
                "send recovery credentials only using stdin"
            );
            let result = adp::bindings::command(&home, &method, &value);
            if let Some(Value::String(secret)) = value.get_mut("passphrase") {
                zeroize::Zeroize::zeroize(secret);
            }
            result
        }
        Cmd::Call { method, params } => rpc(&method, serde_json::from_str(&params)?),
    }
}
#[test]
fn service_installer_commands_parse() {
    for prepared in [false, true] {
        let mut args = vec![
            "adp.exe",
            "--json",
            "client",
            "transfer",
            "--from",
            r"C:\Previous profile",
        ];
        if prepared {
            args.push("--prepared");
        }
        let cli = Cli::try_parse_from(args).unwrap();
        assert!(
            matches!(cli.cmd,Cmd::Client{action:Client::Transfer{from,prepared:flag}} if from==Path::new(r"C:\Previous profile") && flag==prepared)
        );
    }
    Cli::try_parse_from([
        "adp.exe",
        "--json",
        "client",
        "prepare",
        "--from",
        "old",
        "--alias",
        "A",
        "--no-browser",
    ])
    .unwrap();
    Cli::try_parse_from([
        "adp.exe",
        "--json",
        "client",
        "check-prepared",
        "--from",
        "old",
    ])
    .unwrap();
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let value = run(cli.cmd)?;
    if cli.json {
        serde_json::to_writer(io::stdout(), &value)?
    } else {
        serde_json::to_writer_pretty(io::stdout(), &value)?
    }
    writeln!(io::stdout())?;
    Ok(())
}
