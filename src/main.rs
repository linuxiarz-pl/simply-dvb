use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use simply_dvb::app::{AppState, Options};
use simply_dvb::db::Db;
use simply_dvb::{auth, dvb, epg, recorder, web};
use std::io::{BufRead, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

#[derive(Parser)]
#[command(
    name = "simply-dvb",
    version,
    about = "Lightweight DVB-T/T2/C server: HLS, M3U, EPG/XMLTV, recording and a web panel"
)]
struct Cli {
    /// Data directory (database, icons, recordings)
    #[arg(
        long,
        env = "SIMPLY_DVB_DATA_DIR",
        default_value = "/var/lib/simply-dvb",
        global = true
    )]
    data_dir: PathBuf,
    /// DVB device directory
    #[arg(
        long,
        env = "SIMPLY_DVB_DEV_ROOT",
        default_value = "/dev/dvb",
        global = true
    )]
    dev_root: String,
    /// Directory(ies) with .ts files acting as a virtual adapter (tests, demo)
    #[arg(
        long = "virtual-dir",
        env = "SIMPLY_DVB_VIRTUAL_DIR",
        value_delimiter = ',',
        global = true
    )]
    virtual_dirs: Vec<String>,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Runs the server (default)
    Serve {
        /// Address of the web panel and API (streams are available here too)
        #[arg(long, env = "SIMPLY_DVB_LISTEN", default_value = "0.0.0.0:9980")]
        listen: String,
        /// Separate stream/playlist/EPG port without the panel – 9981 by default, like tvheadend's HTTP port
        /// ("off" disables it)
        #[arg(long, env = "SIMPLY_DVB_STREAM_LISTEN", default_value = "0.0.0.0:9981")]
        stream_listen: String,
        /// HTSP port (tvheadend's binary protocol for Kodi, TVHClient, PVR apps) – 9982 by default
        /// ("off" disables it)
        #[arg(long, env = "SIMPLY_DVB_HTSP_LISTEN", default_value = "0.0.0.0:9982")]
        htsp_listen: String,
    },
    /// Manage panel users
    User {
        #[command(subcommand)]
        cmd: UserCmd,
    },
    /// List detected DVB adapters
    Adapters,
    /// Quick tuner test: tune a frequency and list its services
    Tune {
        /// Frequency in MHz
        #[arg(long)]
        freq: f64,
        /// dvbt, dvbt2 or dvbc
        #[arg(long, default_value = "dvbt2")]
        system: String,
        /// Channel bandwidth (MHz) – DVB-T/T2
        #[arg(long, default_value_t = 8)]
        bandwidth: u32,
        /// DVB-T2: PLP id
        #[arg(long)]
        plp: Option<u32>,
        /// DVB-C: symbol rate in kS/s
        #[arg(long, default_value_t = 6900)]
        symbol_rate: u32,
        /// DVB-C: auto, qam64, qam128, qam256
        #[arg(long)]
        modulation: Option<String>,
        /// Adapter id (e.g. adapter0)
        #[arg(long)]
        adapter: Option<String>,
    },
    /// Generates sample multiplexes (.ts) for the virtual adapter
    GenDemo {
        #[arg(long)]
        out: PathBuf,
    },
}

#[derive(Subcommand)]
enum UserCmd {
    /// Adds a user (password read from standard input)
    Add {
        name: String,
        #[arg(long, default_value = "admin")]
        role: String,
    },
    /// Changes a user's password (password read from standard input)
    Passwd { name: String },
    /// List users
    List,
}

fn read_password() -> Result<String> {
    eprint!("Password: ");
    std::io::stderr().flush().ok();
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    let pw = line.trim_end_matches(['\r', '\n']).to_string();
    if pw.chars().count() < 8 {
        bail!("password must be at least 8 characters");
    }
    Ok(pw)
}

#[tokio::main]
async fn main() -> Result<()> {
    {
        use tracing_subscriber::layer::SubscriberExt;
        use tracing_subscriber::util::SubscriberInitExt;
        let filter = tracing_subscriber::EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| "simply_dvb=info,access=info,warn".into());
        // console output + the in-memory buffer shown on the panel's Logs page
        tracing_subscriber::registry()
            .with(filter)
            .with(tracing_subscriber::fmt::layer())
            .with(simply_dvb::logbuf::layer())
            .init();
    }
    let cli = Cli::parse();
    let opts = Options {
        data_dir: cli.data_dir.clone(),
        dev_root: cli.dev_root.clone(),
        virtual_dirs: cli.virtual_dirs.clone(),
        stream_port: None,
        htsp_port: None,
    };
    let default_listen =
        std::env::var("SIMPLY_DVB_LISTEN").unwrap_or_else(|_| "0.0.0.0:9980".into());
    let default_stream =
        std::env::var("SIMPLY_DVB_STREAM_LISTEN").unwrap_or_else(|_| "0.0.0.0:9981".into());
    let default_htsp =
        std::env::var("SIMPLY_DVB_HTSP_LISTEN").unwrap_or_else(|_| "0.0.0.0:9982".into());
    let mut opts = opts;
    match cli.cmd.unwrap_or(Cmd::Serve {
        listen: default_listen,
        stream_listen: default_stream,
        htsp_listen: default_htsp,
    }) {
        Cmd::Serve {
            listen,
            stream_listen,
            htsp_listen,
        } => {
            // values come from /etc/default (systemd does not strip "# comments" after a value)
            let clean = |v: &str| {
                v.split('#')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .trim_matches('"')
                    .to_string()
            };
            let optional = |v: &str, name: &str| -> Result<Option<SocketAddr>> {
                Ok(match clean(v).as_str() {
                    "" | "off" | "none" | "0" => None,
                    v => Some(v.parse::<SocketAddr>().with_context(|| {
                        format!(
                            "invalid --{name} / SIMPLY_DVB_{}: “{v}” (expected e.g. 0.0.0.0:9981)",
                            match name {
                                "listen" => "LISTEN",
                                "stream-listen" => "STREAM_LISTEN",
                                _ => "HTSP_LISTEN",
                            }
                        )
                    })?),
                })
            };
            let listen = optional(&listen, "listen")?
                .context("the panel address (SIMPLY_DVB_LISTEN) cannot be off")?;
            let stream = optional(&stream_listen, "stream-listen")?;
            let htsp = optional(&htsp_listen, "htsp-listen")?;
            opts.stream_port = stream.map(|a| a.port());
            opts.htsp_port = htsp.map(|a| a.port());
            serve(opts, listen, stream, htsp).await
        }
        Cmd::User { cmd } => {
            let db = open_db(&opts).await?;
            match cmd {
                UserCmd::Add { name, role } => {
                    if role != "admin" && role != "viewer" {
                        bail!("role: admin or viewer");
                    }
                    let pw = read_password()?;
                    db.create_user(&name, &auth::hash_password(&pw)?, &role)
                        .await?;
                    println!("User {name} added ({role})");
                }
                UserCmd::Passwd { name } => {
                    let u = db.user_by_name(&name).await?.context("no such user")?;
                    let pw = read_password()?;
                    db.update_user(u.id, Some(&auth::hash_password(&pw)?), None)
                        .await?;
                    println!("Password changed for user {name}");
                }
                UserCmd::List => {
                    for u in db.users().await? {
                        println!("{}\t{}", u.username, u.role);
                    }
                }
            }
            Ok(())
        }
        Cmd::Adapters => {
            let list = dvb::discover(&opts.dev_root);
            if list.is_empty() {
                println!("No DVB adapters detected in {}", opts.dev_root);
            }
            for a in list {
                let sys: Vec<_> = a.delivery_systems.iter().map(|d| d.label()).collect();
                println!("{}\t{}\t{}\t{}", a.id, a.name, a.path, sys.join(", "));
            }
            Ok(())
        }
        Cmd::Tune {
            freq,
            system,
            bandwidth,
            adapter,
            plp,
            symbol_rate,
            modulation,
        } => {
            let mut list = dvb::discover(&opts.dev_root);
            for (i, d) in opts.virtual_dirs.iter().enumerate() {
                list.push(dvb::AdapterInfo {
                    id: format!("virtual{i}"),
                    name: "wirtualny".into(),
                    kind: "virtual".into(),
                    path: d.clone(),
                    delivery_systems: vec![
                        dvb::DeliverySystem::Dvbt,
                        dvb::DeliverySystem::Dvbt2,
                        dvb::DeliverySystem::Dvbc,
                    ],
                });
            }
            let info = list
                .into_iter()
                .find(|a| adapter.as_deref().is_none_or(|id| id == a.id))
                .context("adapter not found")?;
            let delsys =
                dvb::DeliverySystem::parse(&system).context("system: dvbt / dvbt2 / dvbc")?;
            let params = dvb::TuneParams {
                delsys,
                frequency_hz: (freq * 1e6).round() as u64,
                bandwidth_hz: bandwidth * 1_000_000,
                plp_id: plp,
                symbol_rate: delsys.is_cable().then_some(symbol_rate * 1000),
                modulation: modulation.filter(|m| m != "auto"),
            };
            println!("{}: strojenie {}", info.id, params.describe());
            let found = tokio::task::spawn_blocking(move || -> Result<_> {
                let mut src = dvb::open(&info)?;
                let cancel = AtomicBool::new(false);
                dvb::scan::scan_frequency(
                    src.as_mut(),
                    &params,
                    Duration::from_secs(5),
                    Duration::from_secs(15),
                    &cancel,
                )
            })
            .await??;
            match found {
                None => println!("No lock."),
                Some(m) => {
                    println!(
                        "LOCK  network: {}  ONID {} TSID {}",
                        m.network_name, m.onid, m.ts_id
                    );
                    println!("Signal: {:?}", m.signal);
                    for s in m.services {
                        let codecs: Vec<_> = s.streams.iter().map(|x| x.kind.label()).collect();
                        println!(
                            "  {:>5} {:<4} LCN {:<4} {:<30} [{}]{}",
                            s.sid,
                            s.kind,
                            s.lcn.map(|l| l.to_string()).unwrap_or_default(),
                            s.name,
                            codecs.join(", "),
                            if s.scrambled { " (kodowany)" } else { "" }
                        );
                    }
                }
            }
            Ok(())
        }
        Cmd::GenDemo { out } => {
            std::fs::create_dir_all(&out)?;
            let t = chrono::Utc::now().timestamp();
            let muxes: [(u32, u16, u16, [&str; 2]); 2] = [
                (538, 0x0001, 0x0101, ["Demo Jeden HD", "Demo Info"]),
                (554, 0x0002, 0x0201, ["Demo Sport HD", "Demo Kino"]),
            ];
            let has_ffmpeg = std::process::Command::new("ffmpeg")
                .arg("-version")
                .output()
                .is_ok_and(|o| o.status.success());
            for (idx, (mhz, tsid, sid, names)) in muxes.into_iter().enumerate() {
                let m = simply_dvb::ts::testgen::GenMux::sample(tsid, sid, &names, t);
                let path = out.join(format!("{mhz}.ts"));
                let data = if has_ffmpeg {
                    println!("{}: generating ffmpeg test picture…", path.display());
                    demo_ffmpeg(&m, idx)?
                } else {
                    println!(
                        "{}: ffmpeg not found – synthetic stream (no picture)",
                        path.display()
                    );
                    m.generate(30)
                };
                std::fs::write(&path, data)?;
            }
            println!("Run: simply-dvb --virtual-dir {} serve", out.display());
            Ok(())
        }
    }
}

/// Demo multiplex with real video (ffmpeg) and simply-dvb NIT/EIT tables.
fn demo_ffmpeg(m: &simply_dvb::ts::testgen::GenMux, idx: usize) -> Result<Vec<u8>> {
    let a = &m.services[0];
    let b = &m.services[1];
    let src = if idx == 0 { "testsrc2" } else { "smptehdbars" };
    let args: Vec<String> = vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-f".into(),
        "lavfi".into(),
        "-i".into(),
        format!("{src}=size=1280x720:rate=25"),
        "-f".into(),
        "lavfi".into(),
        "-i".into(),
        "sine=frequency=440:sample_rate=48000".into(),
        "-f".into(),
        "lavfi".into(),
        "-i".into(),
        "testsrc=size=720x576:rate=25".into(),
        "-f".into(),
        "lavfi".into(),
        "-i".into(),
        "sine=frequency=660:sample_rate=48000".into(),
        "-t".into(),
        "60".into(),
        "-map".into(),
        "0:v".into(),
        "-map".into(),
        "1:a".into(),
        "-map".into(),
        "2:v".into(),
        "-map".into(),
        "3:a".into(),
        "-c:v".into(),
        "libx264".into(),
        "-preset".into(),
        "veryfast".into(),
        "-g".into(),
        "25".into(),
        "-b:v".into(),
        "2M".into(),
        "-c:a:0".into(),
        "aac".into(),
        "-c:a:1".into(),
        "mp2".into(),
        "-b:a".into(),
        "128k".into(),
        "-program".into(),
        format!("title={}:program_num={}:st=0:st=1", a.name, a.sid),
        "-program".into(),
        format!("title={}:program_num={}:st=2:st=3", b.name, b.sid),
        "-metadata".into(),
        "service_provider=Demo".into(),
        "-mpegts_transport_stream_id".into(),
        m.ts_id.to_string(),
        "-mpegts_original_network_id".into(),
        m.onid.to_string(),
        "-f".into(),
        "mpegts".into(),
        "pipe:1".into(),
    ];
    let o = std::process::Command::new("ffmpeg").args(&args).output()?;
    if !o.status.success() {
        bail!("ffmpeg: {}", String::from_utf8_lossy(&o.stderr));
    }
    Ok(m.inject_si(&o.stdout, 2000))
}

async fn open_db(opts: &Options) -> Result<Db> {
    std::fs::create_dir_all(&opts.data_dir)
        .with_context(|| format!("creating directory {}", opts.data_dir.display()))?;
    let path = opts.data_dir.join("simply-dvb.db");
    // Database created before the project was renamed (simple-dvbt): take it over once.
    let legacy = opts.data_dir.join("simple-dvbt.db");
    if !path.exists() && legacy.exists() {
        for ext in ["", "-wal", "-shm"] {
            let from = PathBuf::from(format!("{}{ext}", legacy.display()));
            if from.exists() {
                std::fs::rename(&from, format!("{}{ext}", path.display()))
                    .with_context(|| format!("renaming {}", from.display()))?;
            }
        }
        tracing::info!("renamed legacy database simple-dvbt.db to simply-dvb.db");
    }
    Db::open(&path).await
}

async fn serve(
    opts: Options,
    listen: SocketAddr,
    stream_listen: Option<SocketAddr>,
    htsp_listen: Option<SocketAddr>,
) -> Result<()> {
    let db = open_db(&opts).await?;
    if db.user_count().await? == 0 {
        let pw = auth::random_token(12);
        db.create_user("admin", &auth::hash_password(&pw)?, "admin")
            .await?;
        let path = opts.data_dir.join("initial-admin-password.txt");
        let _ = std::fs::write(&path, format!("admin\n{pw}\n"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
        tracing::warn!(
            "Created account 'admin' with password: {pw}  (also saved in {})",
            path.display()
        );
    }
    let (state, epg_rx) = AppState::new(db, opts).await?;
    let adapters = state.tuners.adapters();
    if adapters.is_empty() {
        tracing::warn!("no DVB adapters detected – check /dev/dvb and permissions (video group)");
    }
    for a in &adapters {
        tracing::info!("adapter {}: {} ({})", a.id, a.name, a.path);
    }

    tokio::spawn(epg::writer_task(state.clone(), epg_rx));
    tokio::spawn(epg::grabber_task(state.clone()));
    tokio::spawn(epg::xmltv_task(state.clone()));
    tokio::spawn(recorder::scheduler_task(state.clone()));
    tokio::spawn(simply_dvb::stats::sampler_task(state.clone()));
    tokio::spawn(simply_dvb::scanjob::idle_scan_task(state.clone()));
    tokio::spawn(simply_dvb::acl::resolver_task(state.clone()));
    {
        let st = state.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                st.tuners.reap();
                st.hls.reap();
                st.clients.reap(st.settings().hls_idle_seconds as i64);
            }
        });
    }

    let app = web::router(state.clone());
    let listener = tokio::net::TcpListener::bind(listen)
        .await
        .with_context(|| format!("listening on {listen}"))?;
    tracing::info!(
        "simply-dvb {} – panel: http://{listen}/",
        env!("CARGO_PKG_VERSION")
    );
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let mut servers = tokio::task::JoinSet::new();
    if let Some(addr) = stream_listen {
        if addr == listen {
            anyhow::bail!("the stream port must differ from the panel port");
        }
        let app = web::stream_router(state.clone());
        let mut rx = stop_rx.clone();
        let st = state.clone();
        servers.spawn(async move {
            // The port may still be used by tvheadend during a migration: keep the panel running
            // (streams are served on the panel port too) and take the port over once it is free.
            let mut warned = false;
            let l = loop {
                match tokio::net::TcpListener::bind(addr).await {
                    Ok(l) => break l,
                    Err(e) => {
                        if !warned {
                            tracing::warn!(
                                "stream port {addr} unavailable ({e}) – is tvheadend still running? \
                                 Streams stay available on the panel port; retrying every 15 s"
                            );
                            warned = true;
                        }
                        tokio::select! {
                            _ = tokio::time::sleep(Duration::from_secs(15)) => {}
                            _ = rx.wait_for(|v| *v) => return Ok(()),
                        }
                    }
                }
            };
            st.stream_port_active.store(true, Ordering::Relaxed);
            tracing::info!(
                "streams (tvheadend-compatible): http://{addr}/playlist  ·  http://{addr}/xmltv"
            );
            axum::serve(l, app.into_make_service_with_connect_info::<SocketAddr>())
                .with_graceful_shutdown(async move {
                    let _ = rx.wait_for(|v| *v).await;
                })
                .await
        });
    }
    // a port can only serve one protocol: catch configurations where two of them collide
    let htsp_listen = match htsp_listen {
        Some(a)
            if a.port() == listen.port() || Some(a.port()) == stream_listen.map(|s| s.port()) =>
        {
            tracing::error!(
                "HTSP port {} is the same as the {} port – HTSP disabled. Set SIMPLY_DVB_HTSP_LISTEN to a free port \
                 (tvheadend layout: panel 9990, streams 9981, HTSP 9982)",
                a.port(),
                if a.port() == listen.port() { "panel" } else { "stream" }
            );
            None
        }
        other => other,
    };
    if let Some(addr) = htsp_listen {
        let mut rx = stop_rx.clone();
        let st = state.clone();
        servers.spawn(async move {
            // like the stream port: wait for tvheadend to release 9982 during a migration
            let mut warned = false;
            let l = loop {
                match tokio::net::TcpListener::bind(addr).await {
                    Ok(l) => break l,
                    Err(e) => {
                        if !warned {
                            tracing::warn!(
                                "HTSP port {addr} unavailable ({e}) – is tvheadend still running? Retrying every 15 s"
                            );
                            warned = true;
                        }
                        tokio::select! {
                            _ = tokio::time::sleep(Duration::from_secs(15)) => {}
                            _ = rx.wait_for(|v| *v) => return Ok(()),
                        }
                    }
                }
            };
            st.htsp_port_active.store(true, Ordering::Relaxed);
            tracing::info!("HTSP (Kodi, TVHClient, PVR apps): {addr}");
            simply_dvb::htsp::serve(st, l, rx).await;
            Ok(())
        });
    }
    {
        let mut rx = stop_rx.clone();
        servers.spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(async move {
                let _ = rx.wait_for(|v| *v).await;
            })
            .await
        });
    }
    let st = state.clone();
    tokio::spawn(async move {
        let ctrl_c = tokio::signal::ctrl_c();
        #[cfg(unix)]
        let term = async {
            if let Ok(mut s) =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            {
                s.recv().await;
            }
        };
        #[cfg(not(unix))]
        let term = std::future::pending::<()>();
        tokio::select! { _ = ctrl_c => {}, _ = term => {} }
        tracing::info!("shutting down…");
        st.shutting_down.store(true, Ordering::Relaxed);
        st.hls.stop_all();
        let _ = stop_tx.send(true);
    });
    while let Some(r) = servers.join_next().await {
        r??;
    }
    state.tuners.shutdown();
    Ok(())
}
