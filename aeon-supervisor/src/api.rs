//! Top-level router for the supervisor's HTTPS endpoint. Combines:
//!   - Static SvelteKit asset serving (under /)
//!   - JSON REST API (under /api/...)
//!   - Streamer proxy (snapshot/stream/state)
//!   - HID proxy (logical input ops)

use anyhow::{Context, Result};
use axum::body::Body;
use axum::extract::State;
use axum::http::{Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;
use tower_http::services::{ServeDir, ServeFile};
use tower_http::trace::TraceLayer;

/// True when the supervisor runs as the headless "Orb server" (Docker on
/// Mac / DGX Spark / x86) rather than on a Raspberry Pi. Set via `AEON_SERVER=1`.
/// In this mode there's no HID gadget, no video capture, no GPIO, and no
/// host-network appliance (WiFi/firewall/VPN/Tor/DNSCrypt) — the web hides
/// those, and startup skips their background tasks. The cross-platform
/// surface (IPFS/Model Share, Agent Dashboard, terminal, tokens, MCP/REST)
/// runs unchanged. Read once.
pub fn server_mode() -> bool {
    use std::sync::OnceLock;
    static M: OnceLock<bool> = OnceLock::new();
    *M.get_or_init(|| {
        std::env::var("AEON_SERVER")
            .map(|v| !v.is_empty() && v != "0")
            .unwrap_or(false)
    })
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct Config {
    pub listen: String,
    pub web_root: PathBuf,
    pub streamer_sock: PathBuf,
    pub hid_sock: PathBuf,
    pub cert_path: PathBuf,
    pub key_path: PathBuf,
    pub auth_path: PathBuf,
    pub tokens_path: PathBuf,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            listen: "0.0.0.0:443".into(),
            web_root: PathBuf::from("/usr/share/aeon/web"),
            streamer_sock: PathBuf::from("/run/aeon/streamer.sock"),
            hid_sock: PathBuf::from("/run/aeon/hid.sock"),
            cert_path: PathBuf::from("/etc/aeon/cert.pem"),
            key_path: PathBuf::from("/etc/aeon/key.pem"),
            auth_path: PathBuf::from("/etc/aeon/auth.toml"),
            tokens_path: PathBuf::from("/etc/aeon/tokens.toml"),
        }
    }
}

impl Config {
    pub fn load(path: PathBuf) -> Result<Self> {
        if path.exists() {
            let text = std::fs::read_to_string(&path)
                .with_context(|| format!("reading {}", path.display()))?;
            Ok(toml::from_str(&text)?)
        } else {
            tracing::warn!(path = %path.display(), "config missing, using defaults");
            Ok(Self::default())
        }
    }
}

#[derive(Clone)]
pub struct AppState {
    pub cfg: Arc<Config>,
    pub auth: Arc<crate::auth::AuthStore>,
    pub stores: Arc<crate::macros::Stores>,
    /// Long-lived hyper-util Client for proxying to the streamer/hid
    /// unix sockets. Has to live as long as any streaming response
    /// body — when the Client is dropped, its connection pool drops
    /// with it, killing in-flight long-lived streams like /api/streamer/stream.
    /// Sharing one Client across all requests is also the right design
    /// per axum/hyper conventions.
    pub uds_client_empty: Arc<
        hyper_util::client::legacy::Client<
            hyperlocal::UnixConnector,
            http_body_util::Empty<bytes::Bytes>,
        >,
    >,
    pub uds_client_full: Arc<
        hyper_util::client::legacy::Client<
            hyperlocal::UnixConnector,
            http_body_util::Full<bytes::Bytes>,
        >,
    >,
}

pub fn build_router(cfg: Config) -> Router {
    use hyper_util::client::legacy::Client;
    use hyper_util::rt::TokioExecutor;

    let auth = crate::auth::AuthStore::load(&cfg.auth_path, &cfg.tokens_path);
    if auth.is_open() {
        // Not set up yet: make sure there is a setup code for the wizard to ask for.
        crate::auth::ensure_setup_code();
    }
    let stores = crate::macros::Stores::default();
    stores.ensure_dirs();
    let uds_client_empty: Client<_, http_body_util::Empty<bytes::Bytes>> =
        Client::builder(TokioExecutor::new()).build(hyperlocal::UnixConnector);
    let uds_client_full: Client<_, http_body_util::Full<bytes::Bytes>> =
        Client::builder(TokioExecutor::new()).build(hyperlocal::UnixConnector);
    let state = AppState {
        cfg: Arc::new(cfg.clone()),
        auth: Arc::new(auth),
        stores: Arc::new(stores),
        uds_client_empty: Arc::new(uds_client_empty),
        uds_client_full: Arc::new(uds_client_full),
    };

    let api = Router::new()
        // ── Always-open (no auth required) ──
        // /api/auth/me lets the SPA discover state (open / locked / authed).
        .route("/auth/me", get(crate::auth::me))
        .route("/login", post(crate::auth::login))
        .route("/logout", post(crate::auth::logout))
        // Setup wizard (only works in Open state; the handler checks state)
        .route("/setup/password", post(crate::auth::setup_password))
        // ── Authenticated below ──
        // System
        .route("/state", get(crate::proxy::supervisor_state))
        // Streamer
        .route("/streamer/state", get(crate::proxy::streamer_state))
        .route("/streamer/snapshot", get(crate::proxy::streamer_snapshot))
        .route("/streamer/stream", get(crate::proxy::streamer_stream))
        // v64: H.264 low-latency live view over WebSocket (WebCodecs client).
        .route("/streamer/ws", get(crate::proxy::streamer_ws))
        .route("/streamer/relaunch", post(crate::proxy::streamer_relaunch))
        // P1: on-demand screen recording (proxied to the streamer's record API).
        .route("/streamer/record/start", post(crate::proxy::record_start))
        .route("/streamer/record/stop", post(crate::proxy::record_stop))
        .route("/streamer/record/state", get(crate::proxy::record_state))
        .route("/streamer/recordings", get(crate::proxy::list_recordings))
        .route("/streamer/recordings/:id",
            get(crate::proxy::get_recording).delete(crate::proxy::delete_recording))
        .route("/streamer/recordings/:id/thumb", get(crate::proxy::get_recording_thumb))
        // Agent Dash — Connected Systems registry + SSH key provisioning.
        .route("/agent/pubkey", get(crate::agent_connect::get_pubkey))
        // Discover devices on the Pi's tailnet (tailscale status --json) so the
        // user can add a system by its Tailscale address — reachable over the
        // tailnet from any network, not just the Pi's current LAN. Admin-only
        // via the /api/agent/ scope gate.
        .route("/agent/tailscale/devices", get(crate::agent_connect::tailscale_devices))
        .route("/agent/systems",
            get(crate::agent_connect::list_systems).post(crate::agent_connect::add_system))
        .route("/agent/systems/:id", axum::routing::delete(crate::agent_connect::remove_system))
        .route("/agent/systems/:id/register", post(crate::agent_connect::register_system))
        .route("/agent/systems/:id/test", post(crate::agent_connect::test_system))
        .route("/agent/systems/:id/metrics", get(crate::agent_connect::system_metrics))
        .route("/agent/systems/:id/power", post(crate::agent_connect::power_system))
        // E2: multi-pane web SSH terminal. WebSocket upgrade → interactive
        // ssh PTY against the system (agent-connect key). Admin-only via the
        // /api/agent/ deny-list; the same-origin session cookie authenticates.
        .route("/agent/systems/:id/terminal/ws", get(crate::terminal::terminal_ws))
        // E4: Container Management — list/start/stop/restart + compose read/
        // write/up/down (all over the agent-connect SSH key; admin scope).
        .route("/agent/systems/:id/containers", get(crate::agent_connect::list_containers))
        .route("/agent/systems/:id/containers/:name/action", post(crate::agent_connect::container_action))
        .route(
            "/agent/systems/:id/compose",
            get(crate::agent_connect::compose_get).put(crate::agent_connect::compose_put),
        )
        .route("/agent/systems/:id/compose/action", post(crate::agent_connect::compose_action))
        // E5: Easy Deploy — curated model+container catalog (with template
        // flags) + what's already on the box; POST kicks off a background
        // pull+up into a unique ~/aeon-deploy/<name>/; status drives the
        // progress bar. dgx or any docker+GPU box.
        .route("/agent/systems/:id/deploy/catalog", get(crate::agent_connect::deploy_catalog))
        .route("/agent/systems/:id/deploy", post(crate::agent_connect::deploy_image))
        .route("/agent/systems/:id/deploy/status", get(crate::agent_connect::deploy_status))
        // Push an IPFS-shared model DOWN to the Orb's library, then rsync it to
        // this connected system over the agent-connect SSH key. Background;
        // status carries live percent.
        .route("/agent/systems/:id/models/push", post(crate::agent_connect::push_model))
        .route("/agent/systems/:id/models/push/status", get(crate::agent_connect::push_status))
        // Browse the target's directories for the "push to a specific folder" picker.
        .route("/agent/systems/:id/browse", get(crate::agent_connect::browse_system))
        .route("/agent/systems/:id/agents", get(crate::agent_connect::system_agents))
        .route("/agent/systems/:id/usage", get(crate::agent_connect::system_usage))
        // F7b: deploy a NEW persona — create the workspace + SOUL/IDENTITY,
        // register the OpenClaw agent, set identity, reload the gateway; return
        // the remaining (secret-bearing) Matrix/voice steps for the admin. The
        // base64 persona text can be sizable → raise the JSON body limit.
        .route(
            "/agent/systems/:id/personas",
            post(crate::agent_connect::agent_create_persona)
                .layer(axum::extract::DefaultBodyLimit::max(8 * 1024 * 1024)),
        )
        .route("/agent/systems/:id/agents/:aid/detail", get(crate::agent_connect::agent_detail))
        .route(
            "/agent/systems/:id/agents/:aid/provision",
            post(crate::agent_connect::provision_agent).delete(crate::agent_connect::deprovision_agent),
        )
        .route(
            "/agent/systems/:id/agents/:aid/ssh",
            post(crate::agent_connect::grant_ssh)
                .patch(crate::agent_connect::toggle_ssh_admin)
                .delete(crate::agent_connect::revoke_ssh),
        )
        // E1: per-agent profile photo → Matrix avatar (upload to the gateway's
        // Dendrite media repo + set avatar_url). POST body is base64 image so
        // raise the default 2MB body limit for the JSON payload.
        .route(
            "/agent/systems/:id/agents/:aid/avatar",
            get(crate::agent_connect::agent_avatar_get)
                .post(crate::agent_connect::agent_avatar_set)
                .layer(axum::extract::DefaultBodyLimit::max(16 * 1024 * 1024)),
        )
        // E1: per-agent corpus browse/view + write. List files + read one + upload/
        // overwrite (POST, base64 body) + delete (DELETE ?path=) — all traversal-
        // guarded under <workspace>/memory/<id>-corpus on the gateway. Base64 file
        // payload → raise the default 2MB body limit on the file route.
        .route("/agent/systems/:id/agents/:aid/corpus", get(crate::agent_connect::agent_corpus_list))
        .route(
            "/agent/systems/:id/agents/:aid/corpus/file",
            get(crate::agent_connect::agent_corpus_file)
                .post(crate::agent_connect::agent_corpus_file_put)
                .delete(crate::agent_connect::agent_corpus_file_delete)
                .layer(axum::extract::DefaultBodyLimit::max(12 * 1024 * 1024)),
        )
        // F7a: per-agent persona files — view/edit SOUL.md + IDENTITY.md in the
        // agent's workspace (traversal-guarded to those two filenames; base64
        // write over the agent-connect SSH key). ?which=soul|identity.
        .route(
            "/agent/systems/:id/agents/:aid/persona-file",
            get(crate::agent_connect::agent_persona_file_get)
                .put(crate::agent_connect::agent_persona_file_put),
        )
        // E1: per-agent effective TTS voice (override or gateway default) +
        // clone-name vs designer-description classification + voip-env values.
        .route("/agent/systems/:id/agents/:aid/voice", get(crate::agent_connect::agent_voice))
        // Voice management: designer-description + named-clone selection live in
        // the agent's `~/voip-<id>/.env` on the gateway; clone .wav samples live
        // on the DGX. designer/clone set the env; clones lists the DGX samples;
        // clone/upload lands a new .wav on the DGX (20MB body limit) + selects it.
        .route("/agent/systems/:id/agents/:aid/voice/designer", post(crate::agent_connect::agent_voice_designer_put))
        .route("/agent/systems/:id/agents/:aid/voice/clone", post(crate::agent_connect::agent_voice_clone_set))
        .route("/agent/systems/:id/agents/:aid/voice/clones", get(crate::agent_connect::agent_voice_clones_list))
        .route(
            "/agent/systems/:id/agents/:aid/voice/clone/upload",
            post(crate::agent_connect::agent_voice_clone_upload)
                .layer(axum::extract::DefaultBodyLimit::max(20 * 1024 * 1024)),
        )
        // E1: add-skill — custom upload (drop into the gateway's shared skills
        // dir) or quick-add an existing skill; returns the non-invasive
        // skills-array config_change. Base64 file payload → raise body limit.
        .route(
            "/agent/systems/:id/agents/:aid/skill",
            post(crate::agent_connect::add_skill)
                .layer(axum::extract::DefaultBodyLimit::max(48 * 1024 * 1024)),
        )
        // v63: live streamer tuning. fps + jpeg_quality are tunable
        // from the /system page so operators can dial in latency vs
        // smoothness without ssh'ing.
        .route("/streamer/config",
            get(crate::streamer_config::get_config)
                .put(crate::streamer_config::put_config))
        // USB webcam passthrough (expose a video source to the target as a UVC cam)
        .route("/webcam",
            get(crate::webcam::get_webcam)
                .put(crate::webcam::put_webcam))
        // HID
        .route("/hid/status", get(crate::proxy::hid_status))
        .route("/hid/type", post(crate::proxy::hid_type))
        .route("/hid/key", post(crate::proxy::hid_key))
        .route("/hid/click", post(crate::proxy::hid_click))
        .route("/hid/button", post(crate::proxy::hid_button))
        .route("/hid/move", post(crate::proxy::hid_move))
        .route("/hid/move_abs", post(crate::proxy::hid_move_abs))
        .route("/hid/scroll", post(crate::proxy::hid_scroll))
        .route("/hid/persona", post(crate::proxy::hid_persona))
        .route("/hid/release_all", post(crate::proxy::hid_release_all))
        // Macros (named action sequences)
        .route("/macros", get(crate::macros::list_macros))
        .route(
            "/macros/:name",
            get(crate::macros::get_macro)
                .put(crate::macros::put_macro)
                .delete(crate::macros::delete_macro),
        )
        .route("/macros/:name/run", post(crate::macros::run_macro))
        // Prompts (agent playbooks)
        .route("/prompts", get(crate::macros::list_prompts))
        .route(
            "/prompts/:name",
            get(crate::macros::get_prompt)
                .put(crate::macros::put_prompt)
                .delete(crate::macros::delete_prompt),
        )
        // Token management (admin-scope only — enforced in auth middleware)
        .route(
            "/auth/tokens",
            get(crate::auth::list_tokens).post(crate::auth::create_token),
        )
        .route("/auth/tokens/:id", axum::routing::delete(crate::auth::revoke_token))
        .route("/auth/change-password", post(crate::auth::change_password))
        // USB ethernet passthrough state
        .route(
            "/network/usb",
            get(crate::network::get_state).put(crate::network::put_state),
        )
        // Encrypted DNS (DNSCrypt v2 / DoH)
        .route(
            "/network/dnscrypt",
            get(crate::network::get_dnscrypt).put(crate::network::put_dnscrypt),
        )
        // VPN (Tailscale / WireGuard / OpenVPN / Tor / I2P)
        .route(
            "/network/vpn",
            get(crate::network::get_vpn).put(crate::network::put_vpn),
        )
        // Live VPN status — polled by the web UI every few seconds while
        // the VPN section is visible. Returns bootstrap %, peer/circuit
        // list, public IP + country.
        .route("/network/vpn/status", get(crate::network::get_vpn_status))
        // Identity rotation — Tor SIGNAL NEWNYM, Tailscale reset, WG/OVPN
        // reconnect. POST with no body.
        .route("/network/vpn/rotate", post(crate::network::post_vpn_rotate))
        // v57: I2P runtime status — installed/running/bind addresses/
        // browser proxy URL. Read-only; outproxy + enable still flow
        // through /network/vpn since I2P is a VPN provider variant.
        .route("/network/i2p/status", get(crate::i2p::get_status))

        // v59: per-provider VPN wizards (Mullvad / IVPN / AzireVPN).
        // Each runs the provider's REST API: validate account/token,
        // generate WG keypair on Pi, register pubkey with provider,
        // fetch server list, render wg-quick config when user picks
        // a server. Existing vpn.provider=wireguard flow stays for
        // custom configs.
        .route("/network/vpn/providers/catalog",
            get(crate::vpn_providers::api::get_catalog))
        .route("/network/vpn/providers/:id/setup",
            post(crate::vpn_providers::api::setup))
        .route("/network/vpn/providers/:id/state",
            get(crate::vpn_providers::api::get_state))
        .route("/network/vpn/providers/:id/select",
            post(crate::vpn_providers::api::select))
        .route("/network/vpn/providers/:id/pick-fastest",
            post(crate::vpn_providers::api::pick_fastest))
        .route("/network/vpn/providers/:id/refresh",
            post(crate::vpn_providers::api::refresh_servers))
        // v77: AirVPN-only — auto-pull a mode's config package from AirVPN's
        // generator (download=zip) and store it per-mode. No manual paste.
        .route("/network/vpn/providers/:id/generate",
            post(crate::vpn_providers::api::generate))
        // WiFi management — scan, connect, current state. Used by the
        // /setup-wifi captive-portal page during AP-fallback mode and
        // by the authenticated /wifi panel for ongoing management.
        .route("/wifi/scan", get(crate::wifi::scan))
        .route("/wifi/connect", post(crate::wifi::connect))
        .route("/wifi/state", get(crate::wifi::state))
        .route("/wifi/disconnect", post(crate::wifi::disconnect))
        // v63: known-network management + AP-mode + radio toggle.
        .route("/wifi/known", get(crate::wifi::list_known)
            .delete(crate::wifi::forget))
        .route("/wifi/autoconnect", post(crate::wifi::set_autoconnect))
        .route("/wifi/ap", get(crate::wifi::ap_get)
            .put(crate::wifi::ap_set))
        .route("/wifi/radio", post(crate::wifi::radio))
        // Mass storage — manage ISOs uploaded for the USB-CDROM
        // gadget function. Upload endpoint streams to disk; max body
        // limit is raised below.
        .route("/storage", get(crate::storage::list))
        .route("/storage/active", axum::routing::put(crate::storage::put_active))
        .route("/storage/upload",
            post(crate::storage::upload)
                // Disable axum's default 2MB body limit — ISOs are GB-scale
                .layer(axum::extract::DefaultBodyLimit::disable()))
        .route("/storage/:slug", axum::routing::delete(crate::storage::delete))
        // Firewall + NAT + port-forward rules. State is /etc/aeon/firewall.toml;
        // apply layer regenerates iptables-restore rules + executes.
        .route("/firewall/rules",
            get(crate::firewall::list_rules)
                .post(crate::firewall::add_rule))
        .route("/firewall/system-rules",
            get(crate::firewall::list_system_rules))
        .route("/firewall/rules/:id",
            axum::routing::delete(crate::firewall::delete_rule))
        .route("/firewall/rules/:id/move",
            post(crate::firewall::move_rule))
        // SSH key trust store (admin user's authorized_keys).
        .route("/ssh/keys",
            get(crate::ssh_keys::list_keys)
                .post(crate::ssh_keys::add_key))
        .route("/ssh/keys/:id",
            axum::routing::delete(crate::ssh_keys::remove_key))
        // DNS blacklist + query log.
        .route("/dns/log",
            get(crate::dns_log::get_log)
                .put(crate::dns_log::put_log))
        .route("/dns/blacklist",
            get(crate::dns_log::get_blacklist)
                .put(crate::dns_log::put_blacklist))
        .route("/dns/blacklist/import", post(crate::dns_log::import_csv))
        // Subscription sources for the blacklist (StevenBlack, OISD, etc.)
        .route("/dns/sources",
            get(crate::dns_log::list_sources)
                .post(crate::dns_log::add_source))
        .route("/dns/sources/:id",
            axum::routing::put(crate::dns_log::update_source)
                .delete(crate::dns_log::delete_source))
        .route("/dns/sources/:id/refresh", post(crate::dns_log::refresh_source))
        // Security console — throughput + blocked counters + top clients.
        .route("/security/metrics",
            get(crate::security_metrics::get_metrics))
        // Recent blocked packets — populated by the AEON_DROP chain's
        // LOG entries, parsed from the kernel journal on demand.
        .route("/security/blocked",
            get(crate::blocked_log::list))
        // Audit log — recent admin actions and authentication events.
        .route("/audit",
            get(crate::audit::list)
                .delete(crate::audit::clear))
        // System controls — Pi-side reboot / poweroff / health info. Admin scope.
        // v53: renamed reboot/poweroff to pi-reboot/pi-poweroff to disambiguate
        // from /api/target/* (which controls the USB-connected target machine).
        // The old paths stay as aliases for any external scripts that hit them.
        .route("/system/info",        get(crate::system::info))
        .route("/hardware/state",     get(crate::hardware::hardware_state))
        .route("/hardware/hats",      get(crate::hardware::hardware_hats))
        .route("/hardware/hats/check", get(crate::hardware::hardware_stack_check))
        .route("/hardware/chips",     get(crate::hardware::hardware_chips))
        .route("/hardware/i2c",       get(crate::hardware::hardware_i2c))
        .route("/hardware/overlays",  get(crate::hardware::hardware_overlays))
        // Waveshare UPS HAT (E) battery state (relays the aeon-ups daemon's
        // /run/aeon/ups.json; {"present":false} when no HAT).
        .route("/ups",                get(crate::ups::get_ups))
        // Audio in/out volume (BrainCraft WM8960 via amixer); {present:false}
        // when no codec card is fitted. Live mic MP3 for the web console.
        .route("/audio/volume",
            get(crate::audio::get_audio).put(crate::audio::put_audio))
        .route("/audio/stream", get(crate::audio::stream_audio))
        // On-device live vision (OCR / detection over the capture feed).
        .route("/vision/detections",  get(crate::vision::get_detections))
        // OCR-anchored grounding: GET /vision/find?query=Save → ranked text
        // matches with click-ready centres. VLM describe-screen: POST
        // /vision/describe {prompt?} → natural-language read of the screen.
        .route("/vision/find",        get(crate::vision::get_find))
        .route("/vision/describe",    post(crate::vision::post_describe))
        // Hailo — on-device AI accelerator (Hailo-10H AI HAT+): driver/model-zoo
        // install + model deploy/unload. Admin-only over REST (see auth.rs;
        // gated by the /api/hailo/ prefix, NOT allow-listed). All device-specific
        // logic lives in /usr/local/bin/aeon-hailo; this is the control plane.
        .route("/hailo/status",            get(crate::hailo::status))
        .route("/hailo/install",           post(crate::hailo::post_install))
        .route("/hailo/install/status",    get(crate::hailo::get_install_status))
        .route("/hailo/models",            get(crate::hailo::get_models))
        .route("/hailo/models/:id/deploy", post(crate::hailo::post_deploy))
        .route("/hailo/models/:id/unload", post(crate::hailo::post_unload))
        // Mirror every Hailo model already on disk into Model Share.
        .route("/hailo/models/sync-share", post(crate::hailo::post_sync_share))
        // BrainCraft HAT — AI interface + camera viewfinder + local/hosted voice.
        // The aeon-braincraft daemon owns the device; this is the control plane
        // (status relay + config + transient photo/record/say + the button-driven
        // voice-stack install). Normal user auth, like vision/webcam.
        .route("/braincraft/status",  get(crate::braincraft::status))
        .route("/braincraft/config",
            get(crate::braincraft::get_config).put(crate::braincraft::put_config))
        .route("/braincraft/capture", post(crate::braincraft::post_capture))
        .route("/braincraft/record",  post(crate::braincraft::post_record))
        .route("/braincraft/say",     post(crate::braincraft::post_say))
        .route("/braincraft/voice/install",        post(crate::braincraft::voice_install))
        .route("/braincraft/voice/install/status", get(crate::braincraft::voice_install_status))
        // ── Fleet (Phase 1): peer roster over the tailnet/LAN ──
        // /fleet/status is the PEER-facing heartbeat — allow-listed past user
        // auth below, but the handler requires the shared X-Fleet-Token.
        .route("/fleet/status",       get(crate::fleet::get_status))
        // /fleet/roster + /fleet/config are local-web (normal user auth).
        .route("/fleet/roster",       get(crate::fleet::get_roster))
        .route("/fleet/config",
            get(crate::fleet::get_config).put(crate::fleet::put_config))
        // OrbNet — opt-in anonymous Matrix federation over Tor (admin-only; see auth.rs)
        .route("/orbnet/status",          get(crate::orbnet::status))
        .route("/orbnet/enable",          post(crate::orbnet::enable))
        .route("/orbnet/disable",         post(crate::orbnet::disable))
        .route("/orbnet/moderation",      post(crate::orbnet::set_moderation))
        .route("/orbnet/rooms",           get(crate::orbnet::rooms))
        .route("/orbnet/rooms/:id/send",  post(crate::orbnet::send))
        .route("/orbnet/rooms/:id/messages", get(crate::orbnet::room_messages))
        .route("/orbnet/group",           post(crate::orbnet::create_group))
        .route("/orbnet/dm",              post(crate::orbnet::create_dm))
        .route("/orbnet/peer",            post(crate::orbnet::peer))
        .route("/orbnet/persona",         post(crate::orbnet::place_persona))
        .route("/orbnet/personas",        get(crate::orbnet::personas))
        .route("/orbnet/client-password", post(crate::orbnet::set_client_password))
        .route("/orbnet/cert",            get(crate::orbnet::cert))
        .route("/orbnet/rooms/:id/leave", post(crate::orbnet::leave_room))
        .route("/orbnet/rooms/:id/kick",  post(crate::orbnet::kick_member))
        .route("/orbnet/peers",           get(crate::orbnet::peers))
        .route("/orbnet/peer/remove",     post(crate::orbnet::unpeer))
        .route("/orbnet/persona/remove",  post(crate::orbnet::remove_persona))
        .route("/orbnet/persona/update",  post(crate::orbnet::update_persona))
        .route("/orbnet/llm-sources",     get(crate::agent_connect::llm_sources))
        // Hidden Services — host Tor v3 onions (admin-only over REST; agent-capable via MCP)
        .route("/onions/status",  get(crate::onions::status))
        .route("/onions/enable",  post(crate::onions::enable))
        .route("/onions/disable", post(crate::onions::disable))
        .route("/onions/create",  post(crate::onions::create))
        .route("/onions/remove",  post(crate::onions::remove))
        // Aeon Bench — deploy pod + verified-path remote endpoint benches
        .route("/bench/deploy", post(crate::bench::deploy))
        .route("/bench/status", get(crate::bench::status))
        .route("/bench/stop",   post(crate::bench::stop))
        .route("/bench/model-info", get(crate::bench::model_info))
        .route("/bench/updates", get(crate::bench::updates))
        .route("/bench/update",  post(crate::bench::update))
        .route("/bench/ssh_key", get(crate::bench::ssh_key))
        .route("/bench/authorize", post(crate::bench::authorize))
        .route("/bench/scan_endpoints", get(crate::bench::scan_endpoints))
        .route("/bench/run_verified", post(crate::bench::run_verified))
        .route("/bench/jobs", get(crate::bench::jobs))
        // IPFS — local kubo node + gateway (admin-only over REST; agent pin/add via MCP)
        .route("/ipfs/status",  get(crate::ipfs::status))
        .route("/ipfs/enable",  post(crate::ipfs::enable))
        .route("/ipfs/disable", post(crate::ipfs::disable))
        .route("/ipfs/storage", post(crate::ipfs::set_storage))
        .route("/ipfs/pin",     post(crate::ipfs::pin))
        .route("/ipfs/unpin",   post(crate::ipfs::unpin))
        .route("/ipfs/pins",    get(crate::ipfs::pins))
        .route("/ipfs/add",     post(crate::ipfs::add_path))
        // IPFS AI-model sharing — upload streams to disk (body limit disabled,
        // models are GB-scale), then `ipfs add` pins it and the catalog rides
        // the fleet heartbeat so every Orb sees the federated model index.
        .route("/ipfs/models",          get(crate::ipfs::models))
        .route("/ipfs/models/registry", get(crate::ipfs::models_registry))
        .route("/ipfs/models/karma",    get(crate::ipfs::models_karma))
        // Publisher identity — self-sovereign accounts (keypair = identity).
        .route("/publisher/accounts", get(crate::publisher::list_accounts).post(crate::publisher::create_account))
        .route("/publisher/unlock", post(crate::publisher::unlock_account))
        .route("/publisher/lock",   post(crate::publisher::lock_account))
        .route("/publisher/seed",   post(crate::publisher::export_seed))
        // Signed "this key is <account>" statements for posting elsewhere.
        .route("/publisher/proof",  post(crate::publisher::create_proof))
        .route("/publisher/verify", post(crate::publisher::verify_proof))
        .route("/ipfs/models/star",     post(crate::ipfs::star_model))
        // Publisher trust: who this Orb has seen sign models, the operator's
        // trust / block decisions, and this Orb's own verification tally.
        .route("/ipfs/models/trust",    get(crate::ipfs::get_trust).post(crate::ipfs::set_trust))
        .route("/ipfs/models/claim",    post(crate::ipfs::claim_model))
        .route("/ipfs/models/card",     get(crate::ipfs::model_card))
        .route("/ipfs/models/file",     get(crate::ipfs::model_file))
        .route("/ipfs/models/image",    get(crate::ipfs::model_image))
        .route("/ipfs/models/upload",
            post(crate::ipfs::upload_model)
                .layer(axum::extract::DefaultBodyLimit::disable()))
        // Rich share: stream weights (limit disabled), then publish/edit carry
        // the card + README + base64 image as JSON (raise the limit to ~8 MB
        // for the image; the default 2 MB would reject it).
        .route("/ipfs/models/upload-weights",
            post(crate::ipfs::upload_weights)
                .layer(axum::extract::DefaultBodyLimit::disable()))
        .route("/ipfs/models/publish",
            post(crate::ipfs::publish_model)
                .layer(axum::extract::DefaultBodyLimit::max(8 * 1024 * 1024)))
        .route("/ipfs/models/edit",
            post(crate::ipfs::edit_model)
                .layer(axum::extract::DefaultBodyLimit::max(8 * 1024 * 1024)))
        .route("/ipfs/models/import-hf", post(crate::ipfs::import_hf))
        .route("/ipfs/directories", get(crate::ipfs::directory::list_directories).post(crate::ipfs::directory::add_directory))
        .route("/ipfs/directories/remove", post(crate::ipfs::directory::remove_directory))
        .route("/ipfs/directory/search", get(crate::ipfs::directory::search))
        .route("/ipfs/directory/pull", post(crate::ipfs::directory::pull))
        .route("/ipfs/torrents", get(crate::ipfs::directory::torrents))
        // Git Share: a self-hosted git forge, and public repositories on IPFS.
        .route("/git/status", get(crate::ipfs::gitshare::status))
        .route("/git/forge/enable", post(crate::ipfs::gitshare::forge_enable))
        .route("/git/forge/disable", post(crate::ipfs::gitshare::forge_disable))
        .route("/git/forge/settings", post(crate::ipfs::gitshare::forge_settings))
        .route("/git/forge/admin", post(crate::ipfs::gitshare::forge_admin))
        .route("/git/forge/onion", post(crate::ipfs::gitshare::forge_onion))
        .route("/git/share/enable", post(crate::ipfs::gitshare::share_enable))
        .route("/git/share/disable", post(crate::ipfs::gitshare::share_disable))
        .route("/git/repos", get(crate::ipfs::gitshare::repos))
        .route("/git/repos/share", post(crate::ipfs::gitshare::repo_share))
        .route("/git/repos/unshare", post(crate::ipfs::gitshare::repo_unshare))
        .route("/git/repos/sync", post(crate::ipfs::gitshare::repo_sync))
        .route("/git/network", get(crate::ipfs::gitshare::network))
        .route("/git/mirror", post(crate::ipfs::gitshare::mirror))
        .route("/git/unmirror", post(crate::ipfs::gitshare::unmirror))
        // Upstream hash records: what a provider published for an imported
        // model, this Orb's history of asking it again, and the re-check.
        .route("/ipfs/models/upstream", get(crate::ipfs::upstream::get_upstream))
        .route("/ipfs/models/upstream/recheck", post(crate::ipfs::upstream::post_recheck))
        .route("/ipfs/models/upstream/auto", get(crate::ipfs::upstream::get_auto).post(crate::ipfs::upstream::set_auto))
        .route("/ipfs/models/import-ollama", post(crate::ipfs::import_ollama))
        .route("/ipfs/models/import-civitai", post(crate::ipfs::import_civitai))
        .route("/ipfs/models/tokens", get(crate::ipfs::get_source_tokens).post(crate::ipfs::set_source_token))
        .route("/ipfs/models/view", get(crate::ipfs::get_view_settings).post(crate::ipfs::set_view_settings))
        .route("/ipfs/models/seed", get(crate::ipfs::get_seed).post(crate::ipfs::set_seed))
        .route("/ipfs/models/fetch",  post(crate::ipfs::fetch_model))
        .route("/ipfs/models/remove", post(crate::ipfs::remove_model))
        .route("/ipfs/models/purge",  post(crate::ipfs::purge_download))
        // Model LIBRARY: pull a shared model DOWN to this Orb as plain files
        // (re-pushable to connected systems); list what's materialized locally.
        .route("/ipfs/models/library", get(crate::ipfs::models_library))
        .route("/ipfs/models/pull",    post(crate::ipfs::pull_model))
        // External USB/SSD storage: detect drives, format ("Prepare Device"),
        // adopt one as the Orb's data store (IPFS repo + model library).
        .route("/disks",         get(crate::storage_devices::list))
        .route("/disks/status",  get(crate::storage_devices::status))
        .route("/disks/prepare", post(crate::storage_devices::prepare))
        .route("/disks/use",     post(crate::storage_devices::adopt))
        .route("/disks/release", post(crate::storage_devices::release))
        // Optional LAN NAS (Samba) — off by default; RW shares behind a password.
        .route("/nas/status",   get(crate::nas::status))
        .route("/nas/enable",   post(crate::nas::enable))
        .route("/nas/disable",  post(crate::nas::disable))
        .route("/nas/password", post(crate::nas::set_password))
        // Mysterium — bandwidth-sharing dVPN node (admin-only; wallet/payout off-device on mystnodes.co)
        .route("/mysterium/status",  get(crate::mysterium::status))
        .route("/mysterium/enable",  post(crate::mysterium::enable))
        .route("/mysterium/disable", post(crate::mysterium::disable))
        .route("/mysterium/claim",   post(crate::mysterium::claim))
        .route("/mysterium/unclaim", post(crate::mysterium::unclaim))
        .route("/mysterium/services", get(crate::mysterium::services_get).post(crate::mysterium::services_set))
        .route("/mysterium/register", post(crate::mysterium::register))
        .route("/mysterium/beneficiary", post(crate::mysterium::beneficiary))
        .route("/lockdown",               get(crate::lockdown::get_lockdown).post(crate::lockdown::set_lockdown))
        .route("/system/pi-reboot",   post(crate::system::reboot))
        .route("/system/pi-poweroff", post(crate::system::poweroff))
        .route("/system/reboot",      post(crate::system::reboot))
        .route("/system/poweroff",    post(crate::system::poweroff))
        .route("/system/config/export", post(crate::system::config_export))
        .route("/system/config/import", post(crate::system::config_import))
        // Image-version notifier — is a newer Orb image published for this track?
        .route("/system/image-updates", get(crate::image_update::image_updates))
        // OS package updates — on-demand apt upgrade (backgrounded) + auto toggle.
        .route("/system/update",         post(crate::update::apply))
        .route("/system/update/check",   get(crate::update::check))
        .route("/system/update/status",  get(crate::update::status))
        .route("/system/auto-updates",   get(crate::update::auto_status).post(crate::update::auto_set))

        // Target (USB-connected machine) power controls. Soft tap +
        // forced hold via HID Consumer Power button; wake via WoL
        // magic packet over usb0; reboot is hold + 5s + wake.
        .route("/target/info",        get(crate::target::get_info))
        .route("/target/config",      axum::routing::put(crate::target::put_config))
        .route("/target/power-tap",   post(crate::target::power_tap))
        .route("/target/power-hold",  post(crate::target::power_hold))
        .route("/target/wake",        post(crate::target::wake))
        .route("/target/reboot",      post(crate::target::reboot))
        // File transfer to/from target via /var/lib/aeon/files/.
        // Target-facing public server (off by default) spawned in main.rs.
        .route("/files",
            get(crate::file_xfer::list_files))
        .route("/files/config",
            get(crate::file_xfer::get_config)
                .put(crate::file_xfer::put_config))
        .route("/files/upload",
            post(crate::file_xfer::upload)
                .layer(axum::extract::DefaultBodyLimit::disable()))
        .route("/files/:name",
            get(crate::file_xfer::download)
                .delete(crate::file_xfer::delete_file))
        // Shared clipboard — single text snippet stored on the Pi,
        // type-on-target button calls /api/hid/type with the buffer.
        .route("/clipboard",
            get(crate::clipboard::get_clipboard)
                .put(crate::clipboard::put_clipboard)
                .delete(crate::clipboard::delete_clipboard))
        .route("/clipboard/type-on-target",
            post(crate::clipboard::type_on_target))
        // MCP (Model Context Protocol) — Streamable HTTP transport
        .route("/mcp", post(crate::mcp::handle));

    // Apply the auth middleware to all /api routes. The middleware lets
    // /api/auth/me, /api/login, /api/logout, /api/setup/password through
    // without an identity (so the SPA can probe state + do setup), and
    // rejects everything else when the request doesn't carry a valid
    // session cookie / token / Basic auth.
    let api = api.route_layer(middleware::from_fn_with_state(
        state.clone(),
        auth_middleware,
    ));

    // SPA-mode static serving with **200-status** fallback.
    //
    // tower-http's `ServeDir::not_found_service(...)` preserves the outer
    // 404 status even when serving index.html as the fallback body. Chrome
    // treats `404 + HTML` as an error and won't honor the SPA's
    // `history.pushState` navigation on hard reload, so the setup wizard
    // never gets a chance to bootstrap.
    //
    // Fix: serve SvelteKit's hashed asset directory `/_app` via ServeDir
    // (real files → 200 + correct MIME), and register an axum `fallback`
    // handler for everything else. The fallback reads index.html and
    // always returns `200 OK + text/html`. SvelteKit's history router then
    // takes over and renders /setup, /tokens, /login client-side.
    let web_root = cfg.web_root.clone();
    let app_assets = web_root.join("_app");

    let mut app = Router::new()
        .nest("/api", api)
        // SvelteKit's hashed JS/CSS bundles — real files on disk.
        .nest_service("/_app", ServeDir::new(&app_assets));
    // Root-level static assets (favicon set + web manifest). Without explicit
    // routes these hit the SPA fallback below and serve index.html with the
    // wrong MIME — so the browser-tab icon and PWA manifest never loaded.
    for f in [
        "favicon.png", "favicon-16.png", "favicon-32.png", "apple-touch-icon.png",
        "icon-192.png", "icon-512.png", "site.webmanifest", "robots.txt",
    ] {
        let p = web_root.join(f);
        if p.exists() {
            app = app.route_service(&format!("/{f}"), ServeFile::new(p));
        }
    }
    app
        // Always-200 fallback for all SPA routes.
        .fallback(spa_fallback)
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

/// SPA fallback handler: always returns `200 OK` with the body of
/// `<web_root>/index.html` so client-side routes (/setup, /tokens, …) load
/// cleanly on direct URL hits or hard-refresh. SvelteKit's history router
/// then takes over rendering.
async fn spa_fallback(State(state): State<AppState>) -> Response {
    use axum::http::header;
    use tokio::fs;

    let path = state.cfg.web_root.join("index.html");
    match fs::read(&path).await {
        Ok(bytes) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
            .header(header::CACHE_CONTROL, "no-cache")
            .body(Body::from(bytes))
            .unwrap_or_else(|_| {
                (StatusCode::INTERNAL_SERVER_ERROR, "body build").into_response()
            }),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "web_root/index.html missing — is /usr/share/aeon/web populated?",
        )
            .into_response(),
    }
}

/// The single chokepoint that enforces authentication for /api/*.
///
/// Allow-list of unauthenticated endpoints:
///   GET  /api/auth/me            (SPA needs this to know if it should
///                                  show login vs setup vs main UI)
///   POST /api/login              (Basic auth check, sets cookie)
///   POST /api/logout             (clears cookie)
///   POST /api/setup/password     (only valid while state=Open — the
///                                  handler itself enforces that)
///
/// Everything else demands an authenticated identity:
///   - cookie `aeon_session=<hmac-signed>`
///   - `Authorization: Bearer aeon_tok_<...>`
///   - `Authorization: Basic <base64(admin:password)>`
///   - `X-Aeon-Token: aeon_tok_<...>`
///
/// Token scopes are then enforced against the request method + path.
async fn auth_middleware(
    State(state): State<AppState>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let path = req.uri().path();
    let method = req.method().clone();

    // 1. Public allow-list — let these through unconditionally.
    if path == "/auth/me"
        || path == "/login"
        || path == "/logout"
        || path == "/setup/password"
        // Peer-facing fleet heartbeat: gated by the shared X-Fleet-Token inside
        // the handler (fleet.rs), so it must bypass the user-session/token check.
        || path == "/fleet/status"
    {
        return next.run(req).await;
    }

    // 1b. WiFi endpoints are public in Open state ONLY. During first-
    //     boot from the captive portal, the user hasn't set a password
    //     yet, so they need to be able to configure WiFi before they
    //     even reach the password-setup wizard. Once the device is
    //     Locked (a password has been set), WiFi management requires
    //     auth like everything else.
    if state.auth.is_open() && path.starts_with("/wifi/") {
        return next.run(req).await;
    }

    // 2. In Open state, nothing else works — caller must finish setup first.
    if state.auth.is_open() {
        return (
            StatusCode::FORBIDDEN,
            axum::Json(serde_json::json!({
                "ok": false,
                "err": "device not yet configured — POST /api/setup/password first",
            })),
        )
            .into_response();
    }

    // 3. Identify the caller.
    let Some(identity) = crate::auth::identify(&state.auth, req.headers()) else {
        return (
            StatusCode::UNAUTHORIZED,
            axum::Json(serde_json::json!({
                "ok": false,
                "err": "authentication required",
            })),
        )
            .into_response();
    };

    // 4. Enforce scope. The middleware sees the path WITHOUT the /api prefix
    // because we're mounted under nest("/api", ...). Re-add it for scope_allows
    // so the rules can refer to the canonical /api/auth/tokens etc.
    let full_path = format!("/api{}", path);
    if !crate::auth::scope_allows(&identity, &method, &full_path) {
        crate::audit::log(
            &crate::audit::actor_for(&identity),
            "scope_denied",
            &format!("{} {}", method, full_path),
            "fail",
            Some("scope insufficient"),
        );
        return (
            StatusCode::FORBIDDEN,
            axum::Json(serde_json::json!({
                "ok": false,
                "err": format!("scope `{}` not permitted for {} {}",
                    identity.scope.as_str(), method, full_path),
            })),
        )
            .into_response();
    }

    // 5. Decide if this request should land in the audit log. Major
    // mutations only — never GETs, never the chatty HID surface
    // (/hid/click, /hid/move, /hid/type, /hid/scroll, /hid/key,
    // /hid/release_all), never the snapshot/stream feed. Things we DO
    // audit: any non-GET on /network, /storage, /firewall, /ssh,
    // /dns, /wifi, plus persona swaps.
    let auditable_action = if method == axum::http::Method::GET {
        None
    } else if path.starts_with("/network/")
        || path.starts_with("/storage")
        || path.starts_with("/firewall/")
        || path.starts_with("/ssh/")
        || path.starts_with("/dns/")
        || path.starts_with("/wifi/")
    {
        // Construct a stable action label from method + path leaf.
        // e.g. "PUT /api/network/vpn" → "network_vpn_set"
        let leaf = full_path.trim_start_matches("/api/").replace('/', "_");
        Some(format!("{}_{}", method_verb(&method), leaf))
    } else if path == "/hid/persona" && method == axum::http::Method::POST {
        Some("hid_persona_set".to_string())
    } else {
        None
    };

    let actor = crate::audit::actor_for(&identity);
    let detail = format!("{} {}", method, full_path);

    let resp = next.run(req).await;

    if let Some(action) = auditable_action {
        let status = resp.status();
        let (result, err) = if status.is_success() {
            ("ok", None)
        } else {
            ("fail", Some(format!("HTTP {}", status.as_u16())))
        };
        crate::audit::log(&actor, &action, &detail, result, err.as_deref());
    }

    resp
}

/// Map HTTP verb to an audit-action prefix. PUT/POST → "set", DELETE →
/// "delete", POST → "set" / "create" depending on path — we pick the
/// generic "set" for PUT, "create" for POST.
fn method_verb(m: &axum::http::Method) -> &'static str {
    match *m {
        axum::http::Method::PUT => "set",
        axum::http::Method::POST => "set",
        axum::http::Method::DELETE => "delete",
        _ => "call",
    }
}
