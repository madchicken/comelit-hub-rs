mod bridge;
mod covering;
mod dehumidifier;
mod door;
mod light;
mod mdns;
mod thermostat;

use core::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use clap::Parser;
use log::{error, info, warn};
use tokio::sync::RwLock;

use rs_matter::crypto::{default_crypto, Crypto};
use rs_matter::dm::clusters::basic_info::BasicInfoConfig;
use rs_matter::dm::clusters::desc;
use rs_matter::dm::clusters::groups;
use rs_matter::dm::devices::test::{DAC_PRIVKEY, TEST_DEV_ATT, TEST_DEV_COMM};
use rs_matter::dm::endpoints::ROOT_ENDPOINT_ID;
use rs_matter::dm::networks::eth::EthNetwork;
use rs_matter::dm::networks::SysNetifs;
use rs_matter::dm::{Async, DataModel, Dataver, EmptyHandler};
use rs_matter::persist::DirKvBlobStore;
use rs_matter::stack::eth::PreexistingEthernet;
use rs_matter::stack::net::std::StdNetStack;
use rs_matter::stack::MatterStack;
use rs_matter::utils::init::InitMaybeUninit;
use rs_matter::Matter;

use comelit_client_rs::{
    ComelitClient, ComelitObserver, ComelitOptionsBuilder, DeviceStatus, DoorDeviceData, HomeDeviceData,
    ObjectSubtype, State, StatusUpdate, get_secrets,
};
use tokio::sync::mpsc;

use bridge::{
    BridgeMetadata, BridgedEntry, BridgedInfo, ComelitBridgeHandler, CoveringEntry,
    DehumidifierEntry, DoorEntry, LightEntry, ThermostatEntry,
};
use covering::ComelitCoveringHandler;
use dehumidifier::{ComelitDehumidifierOnOffHandler, ComelitHumidityMeasurementHandler, DehumidifierMatterState, DehumidifierMatterSink, MultiDehumidifierObserver};
use door::{ComelitDoorLockHandler, DoorMatterState, MultiDoorObserver};
use light::{ComelitLightHandler, LightState, MultiLightObserver, MqttCommand};
use thermostat::ComelitThermostatHandler;

// ── Basic device information ─────────────────────────────────────────────────
//
// Same vendor/product ID and attestation credentials as rs-matter's built-in
// test device (this remains an uncertified device — see `TEST_DEV_ATT` below),
// but with a distinct name/mDNS-visible identity so it doesn't show up in
// controller apps as "MyTest" / "ACME Test" alongside every other rs-matter
// example on the network, and so it's visibly distinct from the HomeKit
// bridge's "ComelitHUB-HK" (hap/src/bridge.rs).

const COMELIT_DEV_DET: BasicInfoConfig = BasicInfoConfig {
    vendor_name: "Comelit",
    product_name: "Comelit HUB Matter Bridge",
    device_name: "Comelit HUB (Matter)",
    ..rs_matter::dm::devices::test::TEST_DEV_DET
};

// ── DeferredObserver ──────────────────────────────────────────────────────────
//
// Created before discovery so it can be passed to ComelitClient::new, then
// wired to the real MultiLightObserver after the light list is known.

struct DeferredObserver {
    inner: Arc<RwLock<Option<ComelitObserver>>>,
}

#[async_trait]
impl StatusUpdate for DeferredObserver {
    async fn status_update(&self, device: &HomeDeviceData) {
        let guard = self.inner.read().await;
        if let Some(obs) = guard.as_ref() {
            obs.status_update(device).await;
        }
    }
}

// ── CLI args ──────────────────────────────────────────────────────────────────

#[derive(Parser, Debug)]
#[command(name = "comelit-matter", about = "Comelit → Matter bridge")]
struct Args {
    /// Comelit hub hostname or IP
    #[arg(long, env = "COMELIT_HOST")]
    host: String,

    /// Comelit login user
    #[arg(long, env = "COMELIT_USER", default_value = "admin")]
    user: String,

    /// Comelit login password
    #[arg(long, env = "COMELIT_PASSWORD", default_value = "admin")]
    password: String,

    /// Path to the same settings JSON file used by the HAP bridge (the
    /// `mount_*` flags and the `window_covering` and `door` sections are read;
    /// every other field is ignored).
    #[arg(long, env = "COMELIT_SETTINGS")]
    settings: Option<String>,
}

/// The part of the HAP bridge settings JSON (`hap::settings::Settings`) that
/// applies to Matter too. Unknown fields (pairing_code, prometheus_*,
/// doorbell_video, ...) are ignored by serde.
///
/// A missing `mount_*` flag mounts that device type: the HAP bridge always
/// writes them, and a Matter-only settings file may hold just the timings.
#[derive(serde::Deserialize, Default)]
struct MatterSettings {
    #[serde(default)]
    mount_lights: Option<bool>,
    #[serde(default)]
    mount_window_covering: Option<bool>,
    /// Thermostats and the dehumidifiers that come with them.
    #[serde(default)]
    mount_thermo: Option<bool>,
    #[serde(default)]
    mount_doors: Option<bool>,
    #[serde(default)]
    window_covering: comelit_client_rs::covering::WindowCoveringSettings,
    #[serde(default)]
    door: DoorSettings,
}

/// Same fields and defaults as `hap::settings::DoorSettings`, in seconds.
#[derive(serde::Deserialize)]
#[serde(default)]
struct DoorSettings {
    /// How long the door takes to open, and to close.
    opening_closing_time: u64,
    /// How long it stays open.
    opened_time: u64,
}

impl Default for DoorSettings {
    fn default() -> Self {
        Self {
            opening_closing_time: 60,
            opened_time: 60,
        }
    }
}

impl DoorSettings {
    /// How long a door stays unlocked after the open impulse: until it has
    /// opened, stayed open and closed again, as the HAP door shows it.
    fn unlocked_time(&self) -> Duration {
        Duration::from_secs(2 * self.opening_closing_time + self.opened_time)
    }
}

fn mounted(flag: Option<bool>) -> bool {
    flag.unwrap_or(true)
}

fn load_settings(path: &Option<String>) -> MatterSettings {
    match path {
        Some(path) => match std::fs::read_to_string(path) {
            Ok(contents) => serde_json::from_str(&contents).unwrap_or_else(|e| {
                error!("Failed to parse settings file {path}: {e}, using defaults");
                MatterSettings::default()
            }),
            Err(e) => {
                error!("Failed to read settings file {path}: {e}, using defaults");
                MatterSettings::default()
            }
        },
        None => MatterSettings::default(),
    }
}

// ── main ──────────────────────────────────────────────────────────────────────

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    let args = Args::parse();

    // Restart the whole bridge from scratch on any error instead of taking
    // the process down — mirrors the retry loop `hap/src/main.rs` already
    // has around `start_bridge`. There is no graceful-shutdown signal yet
    // (unlike the HAP bridge), so `run_bridge` only ever returns `Ok(())`
    // if the Matter transport thread itself exits normally.
    loop {
        match run_bridge(&args).await {
            Ok(()) => break,
            Err(e) => {
                warn!("Matter bridge exited with error: {e:#}, restarting in 10s...");
                tokio::time::sleep(Duration::from_secs(10)).await;
            }
        }
    }

    Ok(())
}

async fn run_bridge(args: &Args) -> anyhow::Result<()> {
    // ── 1. MQTT command channel ───────────────────────────────────────────────

    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<MqttCommand>();

    // ── 2. Create client with deferred observer ───────────────────────────────

    let deferred_slot: Arc<RwLock<Option<ComelitObserver>>> = Arc::new(RwLock::new(None));
    let deferred = Arc::new(DeferredObserver { inner: deferred_slot.clone() });

    let (mqtt_user, mqtt_password) = get_secrets();
    let options = ComelitOptionsBuilder::default()
        .host(Some(args.host.clone()))
        .port(None)
        .mqtt_user(mqtt_user)
        .mqtt_password(mqtt_password)
        .user(Some(args.user.clone()))
        .password(Some(args.password.clone()))
        .build()?;

    let client = ComelitClient::new(options, Some(deferred as _)).await?;
    client.login(State::Disconnected).await?;

    // ── 3. Discover all lights and window coverings ──────────────────────────

    let settings = load_settings(&args.settings);

    let index = client.fetch_index(2).await?;
    let mut lights_data: Vec<(String, String, bool)> = index
        .iter()
        .filter_map(|entry| {
            if let HomeDeviceData::Light(l) = entry.value() {
                let initial_on =
                    l.status.as_ref().map(|s| s == &DeviceStatus::On).unwrap_or(false);
                let label = l.description.clone().unwrap_or_else(|| entry.key().clone());
                Some((entry.key().clone(), label, initial_on))
            } else {
                None
            }
        })
        .collect();
    lights_data.sort_by(|a, b| a.0.cmp(&b.0));

    let mut covering_data: Vec<(String, String, comelit_client_rs::covering::WindowCoveringState)> = index
        .iter()
        .filter_map(|entry| {
            if let HomeDeviceData::WindowCovering(wc) = entry.value() {
                let label = wc.description.clone().unwrap_or_else(|| entry.key().clone());
                let initial_state = comelit_client_rs::covering::WindowCoveringState::from(wc);
                Some((entry.key().clone(), label, initial_state))
            } else {
                None
            }
        })
        .collect();
    covering_data.sort_by(|a, b| a.0.cmp(&b.0));

    // Prefer the position estimate persisted by whichever bridge ran last
    // (both bridges share `data/misc/<id>.json`): the state derived from the
    // live Comelit status can only ever be 0 or 100, so using it blindly would
    // both forget our own estimate and clobber the HAP bridge's on restart.
    for (id, _, state) in covering_data.iter_mut() {
        *state = comelit_client_rs::covering::WindowCoveringState::from_storage(id)
            .await
            .unwrap_or(*state);
    }

    let mut thermostat_data: Vec<(String, String, comelit_client_rs::thermostat::ThermostatState)> = index
        .iter()
        .filter_map(|entry| {
            if let HomeDeviceData::Thermostat(th) = entry.value() {
                let label = th.description.clone().unwrap_or_else(|| entry.key().clone());
                let initial_state = comelit_client_rs::thermostat::ThermostatState::from(th);
                Some((entry.key().clone(), label, initial_state))
            } else {
                None
            }
        })
        .collect();
    thermostat_data.sort_by(|a, b| a.0.cmp(&b.0));

    let mut dehumidifier_data: Vec<(String, String, comelit_client_rs::humidity::HumidityState)> = index
        .iter()
        .filter_map(|entry| {
            if let HomeDeviceData::Thermostat(th) = entry.value() {
                if th.sub_type == ObjectSubtype::ClimaThermostatDehumidifier {
                    let label = th.description.clone().unwrap_or_else(|| entry.key().clone());
                    let initial_state = comelit_client_rs::humidity::HumidityState::from(th);
                    return Some((entry.key().clone(), label, initial_state));
                }
            }
            None
        })
        .collect();
    dehumidifier_data.sort_by(|a, b| a.0.cmp(&b.0));

    // Doors and gates: the index doesn't always carry their status, ask for it
    // like the HAP bridge does.
    let mut door_data: Vec<(String, String, bool)> = Vec::new();
    if mounted(settings.mount_doors) {
        let doors: Vec<DoorDeviceData> = index
            .iter()
            .filter_map(|entry| match entry.value() {
                HomeDeviceData::Door(d) => Some(d.clone()),
                _ => None,
            })
            .collect();
        for door in doors {
            let status = match client.info::<DoorDeviceData>(&door.id, 1).await {
                Ok(info) => info.into_iter().next().and_then(|d| d.status).or(door.status),
                Err(e) => {
                    warn!("Cannot read the status of door {}: {e}", door.id);
                    door.status
                }
            };
            let label = door.description.clone().unwrap_or_else(|| door.id.clone());
            door_data.push((door.id.clone(), label, door::is_open(status.as_ref())));
        }
        door_data.sort_by(|a, b| a.0.cmp(&b.0));
    }

    // The same `mount_*` flags as the HAP bridge.
    if !mounted(settings.mount_lights) {
        lights_data.clear();
    }
    if !mounted(settings.mount_window_covering) {
        covering_data.clear();
    }
    if !mounted(settings.mount_thermo) {
        thermostat_data.clear();
        dehumidifier_data.clear();
    }

    if lights_data.is_empty()
        && covering_data.is_empty()
        && thermostat_data.is_empty()
        && dehumidifier_data.is_empty()
        && door_data.is_empty()
    {
        return Err(anyhow::anyhow!("No lights, window coverings, thermostats, dehumidifiers or doors to bridge (check the Comelit index and the mount_* settings)"));
    }

    info!(
        "Discovered {} lights, {} window coverings, {} thermostats, {} dehumidifiers, {} doors:",
        lights_data.len(), covering_data.len(), thermostat_data.len(), dehumidifier_data.len(), door_data.len()
    );
    let mut next_ep: u16 = 2;
    for (id, label, on) in &lights_data {
        info!("  ep{}: light {} ({}) — {}", next_ep, label, id, if *on { "ON" } else { "OFF" });
        next_ep += 1;
    }
    for (id, label, state) in &covering_data {
        info!("  ep{}: window covering {} ({}) — pos={}", next_ep, label, id, state.current_position);
        next_ep += 1;
    }
    for (id, label, state) in &thermostat_data {
        info!("  ep{}: thermostat {} ({}) — {:.1}C -> {:.1}C", next_ep, label, id, state.temperature, state.target_temperature);
        next_ep += 1;
    }
    for (id, label, state) in &dehumidifier_data {
        info!("  ep{}: dehumidifier {} ({}) — active={} humidity={:.1}", next_ep, label, id, state.dehumidifier_active, state.humidity);
        next_ep += 1;
    }
    for (id, label, open) in &door_data {
        info!("  ep{}: door {} ({}) — {}", next_ep, label, id, if *open { "open" } else { "closed" });
        next_ep += 1;
    }

    // ── 4. Create shared state and wire up observers ──────────────────────────

    let mut light_states: Vec<Arc<LightState>> = Vec::new();
    let mut ep_id: u16 = 2;
    for (id, _, initial_on) in &lights_data {
        let state = Arc::new(LightState::new(ep_id, id.clone(), *initial_on, cmd_tx.clone()));
        state.signal.signal(());
        light_states.push(state);
        ep_id += 1;
    }

    let covering_config = comelit_client_rs::covering::WindowCoveringConfig {
        opening_time: Duration::from_secs(settings.window_covering.opening_time),
        closing_time: Duration::from_secs(settings.window_covering.closing_time),
    };

    let mut covering_states: Vec<Arc<covering::CoveringState>> = Vec::new();
    for (id, _, initial_state) in &covering_data {
        let shared_state = Arc::new(tokio::sync::Mutex::new(*initial_state));
        let handle = comelit_client_rs::covering::spawn_window_covering_worker(
            id.clone(),
            shared_state,
            client.clone(),
            covering_config,
        );
        let state = Arc::new(covering::CoveringState::new(ep_id, id.clone(), *initial_state, handle));
        state.handle.set_sink(Box::new(covering::MatterCoveringSink::new(state.clone()))).await;
        covering_states.push(state);
        ep_id += 1;
    }

    let mut thermostat_states: Vec<Arc<thermostat::ThermostatMatterState>> = Vec::new();
    for (id, _, initial_state) in &thermostat_data {
        let handle = comelit_client_rs::thermostat::spawn_thermostat_worker(
            id.clone(),
            *initial_state,
            client.clone(),
        );
        let state = Arc::new(thermostat::ThermostatMatterState::new(ep_id, id.clone(), *initial_state, handle));
        state.handle.set_sink(Box::new(thermostat::ThermostatMatterSink::new(state.clone()))).await;
        thermostat_states.push(state);
        ep_id += 1;
    }

    let mut dehumidifier_states: Vec<Arc<DehumidifierMatterState>> = Vec::new();
    for (id, _, initial_state) in &dehumidifier_data {
        let handle = comelit_client_rs::humidity::spawn_humidity_worker(
            id.clone(),
            *initial_state,
            client.clone(),
        );
        let state = Arc::new(DehumidifierMatterState::new(ep_id, id.clone(), *initial_state, handle));
        state.handle.set_sink(Box::new(DehumidifierMatterSink::new(state.clone()))).await;
        dehumidifier_states.push(state);
        ep_id += 1;
    }

    // Doors come last, so adding them keeps the endpoint ids of the others.
    let mut door_states: Vec<Arc<DoorMatterState>> = Vec::new();
    for (id, _, initial_open) in &door_data {
        door_states.push(DoorMatterState::new(
            ep_id,
            id.clone(),
            *initial_open,
            settings.door.unlocked_time(),
            tokio::runtime::Handle::current(),
            cmd_tx.clone(),
        ));
        ep_id += 1;
    }

    let light_observer = Arc::new(MultiLightObserver { states: light_states.clone() });
    let covering_observer = Arc::new(covering::MultiCoveringObserver { states: covering_states.clone() });
    let thermostat_observer = Arc::new(thermostat::MultiThermostatObserver { states: thermostat_states.clone() });
    let dehumidifier_observer = Arc::new(MultiDehumidifierObserver { states: dehumidifier_states.clone() });
    let door_observer = Arc::new(MultiDoorObserver { states: door_states.clone() });

    struct FanOutObserver {
        light: Arc<MultiLightObserver>,
        covering: Arc<covering::MultiCoveringObserver>,
        thermostat: Arc<thermostat::MultiThermostatObserver>,
        dehumidifier: Arc<MultiDehumidifierObserver>,
        door: Arc<MultiDoorObserver>,
    }

    #[async_trait]
    impl StatusUpdate for FanOutObserver {
        async fn status_update(&self, device: &HomeDeviceData) {
            self.light.status_update(device).await;
            self.covering.status_update(device).await;
            self.thermostat.status_update(device).await;
            self.dehumidifier.status_update(device).await;
            self.door.status_update(device).await;
        }
    }

    *deferred_slot.write().await = Some(Arc::new(FanOutObserver {
        light: light_observer,
        covering: covering_observer,
        thermostat: thermostat_observer,
        dehumidifier: dehumidifier_observer,
        door: door_observer,
    }) as _);

    // ── 5. Subscribe to MQTT push for every discovered device ─────────────────

    for (id, _, _) in &lights_data {
        client.subscribe(id).await?;
    }
    for (id, _, _) in &covering_data {
        client.subscribe(id).await?;
    }
    for (id, _, _) in &thermostat_data {
        client.subscribe(id).await?;
    }
    for (id, _, _) in &door_data {
        client.subscribe(id).await?;
    }

    // ── 6. MQTT command executor ──────────────────────────────────────────────

    let exec_client = client.clone();
    tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            let result = exec_client.toggle_device_status(&cmd.device_id, cmd.on).await;
            if let Err(e) = &result {
                error!("MQTT toggle error for {}: {e}", cmd.device_id);
            }
            // The Matter handler may have given up waiting; nothing to do then.
            let _ = cmd.reply.send(result.map_err(|e| e.to_string()));
        }
    });

    // ── 7. Matter server (separate thread, futures_lite executor) ─────────────

    let matter_thread = std::thread::Builder::new()
        .name("matter".into())
        .stack_size(600 * 1024)
        .spawn(move || run_matter(
            light_states, lights_data,
            covering_states, covering_data,
            thermostat_states, thermostat_data,
            dehumidifier_states, dehumidifier_data,
            door_states, door_data,
        ))?;

    matter_thread
        .join()
        .map_err(|_| anyhow::anyhow!("Matter thread panicked"))??;

    Ok(())
}

// ── Matter server ─────────────────────────────────────────────────────────────

/// Bump allocator size of the stack. If it is not enough the stack panics
/// while starting; an unoptimized build needs more than an optimized one.
const BUMP_SIZE: usize = 64 * 1024;

type Stack = MatterStack<'static, BUMP_SIZE, EthNetwork<'static>>;

#[allow(clippy::too_many_arguments)]
fn run_matter(
    light_states: Vec<Arc<LightState>>,
    lights_data: Vec<(String, String, bool)>,
    covering_states: Vec<Arc<covering::CoveringState>>,
    covering_data: Vec<(String, String, comelit_client_rs::covering::WindowCoveringState)>,
    thermostat_states: Vec<Arc<thermostat::ThermostatMatterState>>,
    thermostat_data: Vec<(String, String, comelit_client_rs::thermostat::ThermostatState)>,
    dehumidifier_states: Vec<Arc<DehumidifierMatterState>>,
    dehumidifier_data: Vec<(String, String, comelit_client_rs::humidity::HumidityState)>,
    door_states: Vec<Arc<DoorMatterState>>,
    door_data: Vec<(String, String, bool)>,
) -> anyhow::Result<()> {
    // The stack is large: build it in place on the heap rather than on this
    // thread's stack. A fresh one per call, since `main` restarts the whole
    // bridge (and with it this function) after an error.
    let mut stack_mem = Box::<Stack>::new_uninit();
    stack_mem.init_with(MatterStack::init(&COMELIT_DEV_DET, TEST_DEV_COMM, &TEST_DEV_ATT));
    // SAFETY: fully initialized by `init_with` just above.
    let stack: Box<Stack> = unsafe { stack_mem.assume_init() };
    let matter = stack.matter();

    // Same directory as before the move to `MatterStack` (`$TMPDIR/rs-matter`),
    // so an already commissioned bridge keeps its fabrics.
    let mut store = DirKvBlobStore::new_default();
    let crypto = default_crypto(rand::rng(), DAC_PRIVKEY);
    let mut rand = crypto.rand().map_err(|e| anyhow::anyhow!("rand: {e:?}"))?;

    // Re-hydrates the persisted fabrics; when the bridge is not commissioned
    // yet it also prints the pairing QR code and opens the commissioning window.
    futures_lite::future::block_on(stack.startup(&crypto, &mut store))
        .map_err(|e| anyhow::anyhow!("matter startup: {e:?}"))?;
    let kv = stack.kv(store);

    // Build one BridgedEntry per discovered device.
    let mut entries: Vec<BridgedEntry<'_>> = Vec::new();
    for (state, (device_id, label, _)) in light_states.into_iter().zip(lights_data.iter()) {
        let ep_id = state.ep_id;
        entries.push(BridgedEntry::Light(LightEntry {
            ep_id,
            on_off: ComelitLightHandler::new(Dataver::new_rand(&mut rand), state),
            desc: desc::DescHandler::new(Dataver::new_rand(&mut rand)),
            groups: groups::GroupsHandler::new(Dataver::new_rand(&mut rand), matter),
            bridged: BridgedInfo::new(Dataver::new_rand(&mut rand), label.clone(), device_id.clone()),
        }));
    }
    for (state, (device_id, label, _)) in covering_states.into_iter().zip(covering_data.iter()) {
        let ep_id = state.ep_id;
        entries.push(BridgedEntry::WindowCovering(CoveringEntry {
            ep_id,
            window_covering: ComelitCoveringHandler::new(Dataver::new_rand(&mut rand), state),
            desc: desc::DescHandler::new(Dataver::new_rand(&mut rand)),
            groups: groups::GroupsHandler::new(Dataver::new_rand(&mut rand), matter),
            bridged: BridgedInfo::new(Dataver::new_rand(&mut rand), label.clone(), device_id.clone()),
        }));
    }
    for (state, (device_id, label, _)) in thermostat_states.into_iter().zip(thermostat_data.iter()) {
        let ep_id = state.ep_id;
        entries.push(BridgedEntry::Thermostat(ThermostatEntry {
            ep_id,
            thermostat: ComelitThermostatHandler::new(Dataver::new_rand(&mut rand), state),
            desc: desc::DescHandler::new(Dataver::new_rand(&mut rand)),
            groups: groups::GroupsHandler::new(Dataver::new_rand(&mut rand), matter),
            bridged: BridgedInfo::new(Dataver::new_rand(&mut rand), label.clone(), device_id.clone()),
        }));
    }
    for (state, (device_id, label, _)) in dehumidifier_states.into_iter().zip(dehumidifier_data.iter()) {
        let ep_id = state.ep_id;
        entries.push(BridgedEntry::Dehumidifier(DehumidifierEntry {
            ep_id,
            on_off: ComelitDehumidifierOnOffHandler::new(Dataver::new_rand(&mut rand), state.clone()),
            humidity: ComelitHumidityMeasurementHandler::new(Dataver::new_rand(&mut rand), state),
            desc: desc::DescHandler::new(Dataver::new_rand(&mut rand)),
            groups: groups::GroupsHandler::new(Dataver::new_rand(&mut rand), matter),
            bridged: BridgedInfo::new(Dataver::new_rand(&mut rand), label.clone(), device_id.clone()),
        }));
    }

    for (state, (device_id, label, _)) in door_states.into_iter().zip(door_data.iter()) {
        let ep_id = state.ep_id;
        entries.push(BridgedEntry::Door(DoorEntry {
            ep_id,
            door_lock: ComelitDoorLockHandler::new(Dataver::new_rand(&mut rand), state),
            desc: desc::DescHandler::new(Dataver::new_rand(&mut rand)),
            groups: groups::GroupsHandler::new(Dataver::new_rand(&mut rand), matter),
            bridged: BridgedInfo::new(Dataver::new_rand(&mut rand), label.clone(), device_id.clone()),
        }));
    }

    let agg_desc = desc::DescHandler::new_aggregator(Dataver::new_rand(&mut rand));
    let metadata = BridgeMetadata::new(&entries);
    let bridge = ComelitBridgeHandler::new(agg_desc, entries);

    // The stack binds a dual-stack (IPv4+IPv6) UDP socket by itself, chains
    // the operational network clusters onto endpoint 0, and runs transport,
    // mDNS, the responder and the data model.
    let run = pin!(stack.run_eth(
        PreexistingEthernet::new(StdNetStack::new(), SysNetifs, &(), mdns::create_mdns()),
        &crypto,
        data_model(matter, rand, &metadata, &bridge),
        kv,
        (),
    ));

    futures_lite::future::block_on(run).map_err(|e| anyhow::anyhow!("matter runtime error: {e:?}"))
}

fn data_model<'a>(
    matter: &'a Matter<'a>,
    rand: impl rand::Rng,
    metadata: &'a BridgeMetadata,
    bridge: &'a ComelitBridgeHandler<'a>,
) -> impl DataModel + 'a {
    (
        metadata,
        EmptyHandler
            .chain(
                |e, _| e == ROOT_ENDPOINT_ID,
                Async(Stack::root_handler(matter, &(), rand)),
            )
            .chain(|e, _| e != ROOT_ENDPOINT_ID, bridge),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hap_settings_file_drives_mounts_and_door_timings() {
        let s: MatterSettings = serde_json::from_str(
            r#"{"pairing_code":[1,1,1,2,2,3,3,3],"mount_lights":true,"mount_window_covering":false,
                "mount_thermo":true,"mount_doors":false,"mount_doorbells":false,
                "window_covering":{"opening_time":30,"closing_time":31},
                "door":{"opening_closing_time":10,"opened_time":20}}"#,
        )
        .unwrap();
        assert!(mounted(s.mount_lights));
        assert!(!mounted(s.mount_window_covering));
        assert!(!mounted(s.mount_doors));
        assert_eq!(s.window_covering.opening_time, 30);
        assert_eq!(s.door.unlocked_time(), Duration::from_secs(40));
    }

    #[test]
    fn timings_only_file_mounts_everything() {
        let s: MatterSettings =
            serde_json::from_str(r#"{"window_covering":{"opening_time":30,"closing_time":31}}"#)
                .unwrap();
        assert!(mounted(s.mount_lights) && mounted(s.mount_thermo) && mounted(s.mount_doors));
        assert_eq!(s.door.unlocked_time(), Duration::from_secs(180));
    }
}
