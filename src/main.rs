//! lm-mxl-ndi: start-up and shutdown. Exit codes as the mxl-stack functions:
//! 0, 75 (a port can't be bound, libmxl or the NDI runtime can't be loaded),
//! 78 (invalid configuration), 143 (SIGTERM).

use std::net::SocketAddr;
use std::process::ExitCode;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use lm_mxl_ndi::channels::Channels;
use lm_mxl_ndi::config::Config;
use lm_mxl_ndi::discovered::Discovered;
use lm_mxl_ndi::mxlio::{self, domain};
use lm_mxl_ndi::state::Shared;
use lm_mxl_ndi::{api, channel, ndi, nmos};

const EX_CONFIG: u8 = 78;
const EX_UNAVAILABLE: u8 = 75;
const EX_TERM: u8 = 143;

fn fail(code: u8, message: impl std::fmt::Display) -> ExitCode {
    tracing::error!("{message}");
    eprintln!("lm-mxl-ndi: {message}");
    ExitCode::from(code)
}

fn main() -> ExitCode {
    let config = match Config::from_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("lm-mxl-ndi: invalid configuration: {e}");
            return ExitCode::from(EX_CONFIG);
        }
    };
    tracing_subscriber::fmt()
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .with_writer(std::io::stderr)
        .with_env_filter(tracing_subscriber::EnvFilter::new(format!(
            "{},hyper=warn",
            config.log_level
        )))
        .init();
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => return fail(EX_UNAVAILABLE, format!("tokio runtime: {e}")),
    };
    runtime.block_on(run(config))
}

async fn run(config: Config) -> ExitCode {
    tracing::info!(
        "lm-mxl-ndi {} starting: {}, {} NDI input(s), {} NDI output(s){}, input sync {:?}",
        api::VERSION,
        config.format.name(),
        config
            .channels
            .iter()
            .filter(|c| c.direction == channel::Direction::Input)
            .count(),
        config
            .channels
            .iter()
            .filter(|c| c.direction == channel::Direction::Output)
            .count(),
        if config.channels_seed.is_some() {
            " (NDI_CHANNELS_JSON)"
        } else {
            ""
        },
        config.in_sync
    );
    let tai_offset_s = mxl_nmos::clock::tai_utc_offset_secs();
    if tai_offset_s != mxl_nmos::clock::TAI_UTC_OFFSET_SECS as i64 {
        tracing::error!(
            "timing untrusted: CLOCK_TAI − CLOCK_REALTIME is {tai_offset_s} s, not {} s",
            mxl_nmos::clock::TAI_UTC_OFFSET_SECS
        );
    }
    if let Err(e) = domain::check_scan_path(&config.scan_path) {
        return fail(EX_CONFIG, e);
    }
    if let Err(e) = std::fs::create_dir_all(&config.state_dir) {
        return fail(
            EX_CONFIG,
            format!("NDI_STATE_DIR {}: {e}", config.state_dir.display()),
        );
    }
    let api = match mxlio::load() {
        Ok(a) => a,
        Err(e) => return fail(EX_UNAVAILABLE, e),
    };
    // NDI: the configuration file (discovery server, extra IPs, groups)
    // before the SDK initialises; it reads NDI_CONFIG_DIR once.
    if config.ndi_config_write {
        let json = ndi::config_json(
            config.ndi_discovery_server.as_deref(),
            config.ndi_extra_ips.as_deref(),
            config.ndi_groups.as_deref(),
        );
        let file = config.ndi_config_dir.join("ndi-config.v1.json");
        if let Err(e) = std::fs::create_dir_all(&config.ndi_config_dir).and_then(|_| {
            std::fs::write(&file, serde_json::to_vec_pretty(&json).unwrap_or_default())
        }) {
            return fail(EX_CONFIG, format!("{}: {e}", file.display()));
        }
    }
    // Before any thread of ours reads the environment (the runtime's
    // workers don't).
    std::env::set_var("NDI_CONFIG_DIR", &config.ndi_config_dir);
    let ndi = match ndi::load() {
        Ok(n) => n,
        Err(e) => return fail(EX_UNAVAILABLE, e),
    };
    ndi.start_finder(
        config.ndi_groups.as_deref(),
        config.ndi_extra_ips.as_deref(),
    );
    tracing::info!(
        "NDI {} from {}; discovery {}, extra IPs {}, config {}",
        ndi.version,
        ndi.path.display(),
        config
            .ndi_discovery_server
            .as_deref()
            .unwrap_or("mDNS (Avahi)"),
        config.ndi_extra_ips.as_deref().unwrap_or("none"),
        config.ndi_config_dir.join("ndi-config.v1.json").display()
    );
    for (name, port) in [
        ("WEB_PORT", config.web_port),
        ("NMOS_PORT", config.nmos_port),
    ] {
        if let Err(e) = std::net::TcpListener::bind(("0.0.0.0", port)) {
            return fail(EX_UNAVAILABLE, format!("cannot bind {name} {port}: {e}"));
        }
    }
    let existed = config.output_domain_dir.exists();
    let mut config = config;
    let (created, foreign) = match domain::ensure_output_domain(
        &config.output_domain_dir,
        config.output_domain_id,
        &config.nmos_label,
        config.history_ns,
    ) {
        Ok(d) => {
            tracing::info!(
                "{} output domain {} ({})",
                if d.created { "created" } else { "using" },
                config.output_domain_dir.display(),
                d.id
            );
            config.output_domain_id = d.id;
            (d.created, d.foreign)
        }
        Err(e) => {
            if !existed || e.created {
                let _ = domain::remove_output_domain(&config.output_domain_dir, &config.scan_path);
            }
            return fail(EX_CONFIG, format!("MXL output domain: {e}"));
        }
    };
    let cleanup = config.cleanup_on_exit && !foreign;
    let abort = |config: &Config, code: u8, msg: String| {
        if created {
            let _ = domain::remove_output_domain(&config.output_domain_dir, &config.scan_path);
        }
        fail(code, msg)
    };

    let shared = Shared::new();
    let connections_path = config.state_dir.join("connections.json");
    let channel_map_path = config.state_dir.join("channel_map.json");
    let node = match nmos::build(
        &config,
        shared.clone(),
        connections_path.clone(),
        channel_map_path.clone(),
    ) {
        Ok(n) => n,
        Err(e) => return abort(&config, EX_CONFIG, format!("NMOS: {e}")),
    };
    // The channels to start with. Channel mode: NDI_CHANNELS_JSON, or the
    // list the API left when the environment still holds the same seed.
    // Numbered mode: inputs take the source the API set last time when the
    // environment gives none.
    let saved_path = config.state_dir.join("channels.json");
    let mut start_list = config.channels.clone();
    match &config.channels_seed {
        Some(seed) => {
            start_list = channel::initial(seed, start_list, Channels::load_saved(&saved_path));
        }
        None => {
            let saved: Vec<String> = std::fs::read(config.state_dir.join("sources.json"))
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok())
                .unwrap_or_default();
            for (i, c) in start_list
                .iter_mut()
                .filter(|c| c.direction == channel::Direction::Input)
                .enumerate()
            {
                if c.source.is_empty() {
                    c.source = saved.get(i).cloned().unwrap_or_default();
                }
            }
        }
    }
    let config = Arc::new(config);
    let channels = Channels::new(
        api.clone(),
        ndi.clone(),
        config.clone(),
        shared.clone(),
        node.clone(),
    );
    for c in &start_list {
        if let Err(e) = channels.start(c) {
            shared.stop.store(true, Ordering::Relaxed);
            channels.join_all();
            return abort(&config, EX_UNAVAILABLE, format!("{}: {e}", c.key()));
        }
    }
    tracing::info!(
        "{} channel(s){}",
        start_list.len(),
        if config.channels_seed.is_some() {
            ", channel API enabled"
        } else {
            ""
        }
    );

    // Discovered sources: the ones enabled at the last run are registered
    // before the saved connections are restored, so they come back enabled.
    let discovered = if config.discovered.enabled {
        let d = Discovered::new(
            api.clone(),
            ndi.clone(),
            config.clone(),
            shared.clone(),
            node.clone(),
        );
        let _ = shared.discovered.set(d.clone());
        d.load_saved();
        Some(d)
    } else {
        None
    };

    let saved = nmos::load_connections(&connections_path);
    if !saved.is_empty() {
        for (_, key, reason) in node.restore(saved).await {
            tracing::warn!("saved connection of {key} not restored: {reason}");
        }
    }
    if let Some(map) = nmos::load_channel_map(&channel_map_path) {
        let taken = node.restore_channel_map(map);
        tracing::info!("IS-08 map restored ({taken} channels)");
    }
    let nmos_server = match node.bind(([0, 0, 0, 0], config.nmos_port).into()).await {
        Ok(s) => s,
        Err(e) => return abort(&config, EX_UNAVAILABLE, e.to_string()),
    };
    let web_addr: SocketAddr = ([0, 0, 0, 0], config.web_port).into();
    let web_listener = match tokio::net::TcpListener::bind(web_addr).await {
        Ok(l) => l,
        Err(e) => {
            return abort(
                &config,
                EX_UNAVAILABLE,
                format!("cannot bind WEB_PORT {web_addr}: {e}"),
            )
        }
    };

    api::spawn_cpu_sampler(shared.clone());
    let discovery_thread = match &discovered {
        Some(d) => match d.spawn() {
            Ok(t) => {
                tracing::info!(
                    "discovered sources: on (at most {}, {} received at once; exclude {:?})",
                    config.discovered.max,
                    config.discovered.max_running,
                    config.discovered.exclude
                );
                Some(t)
            }
            Err(e) => return abort(&config, EX_UNAVAILABLE, format!("discovery thread: {e}")),
        },
        None => None,
    };

    let app = api::App {
        config: config.clone(),
        shared: shared.clone(),
        ndi: ndi.clone(),
        node: node.clone(),
        started: Instant::now(),
        channels: channels.clone(),
    };
    let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
    let web = tokio::spawn(async move {
        axum::serve(web_listener, api::router(app))
            .with_graceful_shutdown(async move {
                let _ = stop_rx.wait_for(|s| *s).await;
            })
            .await
    });
    let nmos_task = tokio::spawn(nmos_server.run());
    node.start_registration();
    tracing::info!(
        "web on {web_addr}, NMOS node {} on {}:{}",
        node.node_id(),
        node.host(),
        config.nmos_port
    );

    let term = wait_for_signal().await;
    tracing::info!("shutting down");
    let deadline = config.shutdown_timeout;
    let sequence = async {
        shared.stop.store(true, Ordering::Relaxed);
        let ch = channels.clone();
        let d = discovered.clone();
        let _ = tokio::task::spawn_blocking(move || {
            ch.join_all();
            if let Some(t) = discovery_thread {
                let _ = t.join();
            }
            if let Some(d) = d {
                d.join_all();
            }
        })
        .await;
        node.shutdown(
            deadline
                .saturating_sub(Duration::from_secs(1))
                .max(Duration::from_secs(1)),
        )
        .await;
        if cleanup {
            match domain::remove_output_domain(&config.output_domain_dir, &config.scan_path) {
                Ok(()) => tracing::info!(
                    "removed output domain {}",
                    config.output_domain_dir.display()
                ),
                Err(e) => tracing::error!("output domain cleanup failed: {e}"),
            }
        }
        let _ = stop_tx.send(true);
        let _ = web.await;
        nmos_task.abort();
    };
    if tokio::time::timeout(deadline, sequence).await.is_err() {
        tracing::error!(
            "shutdown did not finish within SHUTDOWN_TIMEOUT_S ({} s)",
            deadline.as_secs()
        );
    }
    if term {
        ExitCode::from(EX_TERM)
    } else {
        ExitCode::SUCCESS
    }
}

/// `true` for SIGTERM, `false` for Ctrl-C.
async fn wait_for_signal() -> bool {
    let mut term = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        Ok(s) => s,
        Err(_) => {
            let _ = tokio::signal::ctrl_c().await;
            return false;
        }
    };
    tokio::select! {
        _ = term.recv() => true,
        _ = tokio::signal::ctrl_c() => false,
    }
}
