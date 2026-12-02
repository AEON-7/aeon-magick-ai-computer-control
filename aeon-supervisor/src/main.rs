//! aeon-supervisor
//!
//! HTTPS frontend for the Aeon Magick AI Computer Control. Serves:
//!   - The SvelteKit web UI (static, baked into the image at build time)
//!   - REST API that wraps the streamer + HID daemon unix sockets
//!   - WebSocket for live state pushes (streamer status, persona changes)
//!   - First-boot setup wizard when in WiFi AP fallback mode
//!
//! Auth: HTTP Basic against an argon2 hash stored in /etc/aeon/auth.toml.
//! Sessions: signed cookie issued on POST /api/login.

// The MCP tools catalog is one large `json!` array; each added tool deepens the
// macro expansion, so lift the recursion limit above the 128 default.
#![recursion_limit = "512"]

use anyhow::Result;
use clap::Parser;
use std::path::PathBuf;
use tracing::info;

mod agent_connect;
mod api;
mod audit;
mod audio;
mod auth;
mod bench;
mod blocked_log;
mod braincraft;
mod captive;
mod dns_log;
mod dnscrypt_relays;
mod dnscrypt_servers;
mod entropy;
mod firewall;
mod fleet;
mod hailo;
mod i2p;
mod image_update;
mod ipfs;
mod lockdown;
mod publisher;
mod macros;
mod mcp;
mod mysterium;
mod nas;
mod network;
mod onions;
mod orbnet;
mod proxy;
mod security_metrics;
mod clipboard;
mod file_xfer;
mod ssh_keys;
mod hardware;
mod storage;
mod storage_devices;
mod streamer_config;
mod system;
mod target;
mod terminal;
mod tls;
mod update;
mod ups;
mod vision;
mod vpn_providers;
mod webcam;
mod webui;
mod wifi;

#[derive(Parser, Debug)]
struct Cli {
    #[arg(long, default_value = "/etc/aeon/supervisor.toml")]
    config: PathBuf,

    #[arg(long, default_value = "info")]
    log: String,

    /// First-boot helper: write a fresh auth.toml with a randomly generated
    /// admin password to PATH (mode 0600), print the plaintext password to
    /// stdout, and exit. Used by /usr/local/bin/aeon-firstboot.
    #[arg(long, value_name = "PATH")]
    generate_auth: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> Result<()> {
    // v59: install a default rustls crypto provider. Both axum-server
    // and ureq depend on rustls 0.23, which since 0.22 stopped auto-
    // picking one. Without this we panic at first TLS handshake with
    // "Could not automatically determine the process-level
    // CryptoProvider from Rustls crate features."
    let _ = rustls::crypto::aws_lc_rs::default_provider()
        .install_default();

    let cli = Cli::parse();
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new(&cli.log))
        .with_target(false)
        .init();

    if let Some(path) = cli.generate_auth {
        let pw = auth::generate_default(&path)?;
        println!("{pw}");
        return Ok(());
    }

    let cfg = api::Config::load(cli.config)?;
    let tls_config = tls::ensure_cert(&cfg).await?;

    info!(listen = cfg.listen, "starting HTTPS");
    let app = api::build_router(cfg.clone());
    let addr: std::net::SocketAddr = cfg.listen.parse()?;

    // Spawn the captive-portal listener on port 80. It serves OS
    // captive-probe URLs (Apple/Android/Microsoft/etc.) with responses
    // that trigger the device's "this network needs sign-in" sheet,
    // and redirects everything else to https://gateway/setup/wifi.
    // Only relevant when aeon-netwatch has installed the iptables
    // PREROUTING redirect from wlan0 80/443 → gateway, but binding
    // unconditionally is cheap and means we don't need a separate
    // service lifecycle.
    // Cross-platform background tasks (run everywhere, incl. the server container):
    // Agent Dash: sample each OpenClaw gateway's /agents roster on a timer and
    // accumulate per-agent token usage locally, so the dashboard can show
    // 30-day / 90-day / 1-year history beyond the gateway's short window.
    tokio::spawn(agent_connect::token_sampler_loop());
    // OrbNet persona responder: placed persona bots reply via their LLM.
    tokio::spawn(orbnet::persona_responder_loop());
    // OrbNet self-heal: finish provisioning if activation was interrupted.
    tokio::spawn(orbnet::reconcile_on_boot());

    // Model Share: sign what this Orb shared before it had a device key. Runs on
    // every flavour (Pi and the headless server container both share models).
    tokio::spawn(async {
        let n = tokio::task::spawn_blocking(ipfs::upgrade_catalog_signatures).await.unwrap_or(0);
        if n > 0 {
            eprintln!("model share: signed {n} previously unsigned model(s) this Orb originated");
        }
    });

    // Model Share: about once a week per imported model, ask its provider
    // what it publishes now and note the answer in the upstream history.
    // Metadata only; the first pass is at least half an hour after startup.
    tokio::spawn(ipfs::upstream::recheck_loop());
    tokio::spawn(ipfs::gitshare::sync_loop());

    // Pi / host-appliance-only background tasks — skipped in the headless
    // server container (no WiFi captive portal, no host iptables/firewall,
    // no Hailo accelerator, no USB-net target file server, no DNSCrypt).
    if !api::server_mode() {
        tokio::spawn(captive::serve());
        tokio::spawn(dns_log::run_refresh_loop());
        tokio::spawn(hailo::reconcile_on_boot());
        // Put the saved user firewall rules back in force (after the network
        // services have had a moment to build their own chains).
        tokio::spawn(async {
            tokio::time::sleep(std::time::Duration::from_secs(20)).await;
            let _ = tokio::task::spawn_blocking(firewall::apply_at_boot).await;
        });
        tokio::spawn(hailo::reconcile_model_share_on_boot());
        // Ensure the AEON_DROP iptables chain exists so DROP rules get logged.
        firewall::ensure_drop_chain();
        // Target-facing HTTP file server (USB-net), off by default.
        file_xfer::maybe_spawn_target_server().await;
    }

    axum_server::bind_rustls(addr, tls_config).serve(app.into_make_service()).await?;
    Ok(())
}
