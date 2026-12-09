use std::pin::Pin;

use rs_matter::dm::clusters::decl::bridged_device_basic_information::{
    self, ClusterHandler as BridgedCH, KeepActiveRequest,
};
use rs_matter::dm::clusters::desc::{self, ClusterHandler as DescCH};
use rs_matter::dm::clusters::groups::{self, ClusterHandler as GroupsCH};
use rs_matter::dm::clusters::decl::thermostat::{self as thermostat_cluster, ClusterAsyncHandler as _};
use rs_matter::dm::clusters::decl::window_covering::{self as covering_cluster, ClusterAsyncHandler as _};
use rs_matter::dm::clusters::decl::on_off::{self as on_off_cluster, ClusterAsyncHandler as _};
use rs_matter::dm::clusters::decl::door_lock::{self as door_lock_cluster, ClusterAsyncHandler as _};
use rs_matter::dm::clusters::decl::relative_humidity_measurement::{
    self as humidity_cluster, ClusterAsyncHandler as _,
};
use rs_matter::dm::devices::{
    DEV_TYPE_AGGREGATOR, DEV_TYPE_BRIDGED_NODE, DEV_TYPE_DOOR_LOCK, DEV_TYPE_ON_OFF_LIGHT,
};
use rs_matter::dm::{
    AsyncHandler, Async as DmAsync, Cluster, Dataver, DeviceType, Endpoint, HandlerContext,
    InvokeContext, InvokeReply, MatchContext, Metadata, Node, ReadContext, ReadReply,
    WriteContext,
};
use rs_matter::error::{Error, ErrorCode};
use rs_matter::tlv::{TLVBuilderParent, Utf8StrBuilder};
use rs_matter::utils::futures::{select, Coalesce};
use rs_matter::{root_endpoint, with};

use crate::covering::ComelitCoveringHandler;
use crate::door::ComelitDoorLockHandler;
use crate::dehumidifier::{ComelitDehumidifierOnOffHandler, ComelitHumidityMeasurementHandler};
use crate::light::ComelitLightHandler;
use crate::thermostat::ComelitThermostatHandler;

// ── Module-level statics for 'static endpoint data ───────────────────────────

const ROOT_EP: Endpoint<'static> = root_endpoint!(eth);

static AGG_DEVICE_TYPES: [DeviceType; 1] = [DEV_TYPE_AGGREGATOR];
static AGG_CLUSTERS: [Cluster<'static>; 1] = [desc::DescHandler::CLUSTER];

static LIGHT_DEVICE_TYPES: [DeviceType; 2] = [DEV_TYPE_ON_OFF_LIGHT, DEV_TYPE_BRIDGED_NODE];
static LIGHT_CLUSTERS: [Cluster<'static>; 4] = [
    desc::DescHandler::CLUSTER,
    groups::GroupsHandler::CLUSTER,
    <BridgedInfo as BridgedCH>::CLUSTER,
    ComelitLightHandler::CLUSTER,
];

const DEV_TYPE_WINDOW_COVERING: DeviceType = DeviceType { dtype: 0x0202, drev: 1 };

static COVERING_DEVICE_TYPES: [DeviceType; 2] = [DEV_TYPE_WINDOW_COVERING, DEV_TYPE_BRIDGED_NODE];
static COVERING_CLUSTERS: [Cluster<'static>; 4] = [
    desc::DescHandler::CLUSTER,
    groups::GroupsHandler::CLUSTER,
    <BridgedInfo as BridgedCH>::CLUSTER,
    ComelitCoveringHandler::CLUSTER,
];

const DEV_TYPE_THERMOSTAT: DeviceType = DeviceType { dtype: 0x0301, drev: 1 };

static THERMOSTAT_DEVICE_TYPES: [DeviceType; 2] = [DEV_TYPE_THERMOSTAT, DEV_TYPE_BRIDGED_NODE];
static THERMOSTAT_CLUSTERS: [Cluster<'static>; 4] = [
    desc::DescHandler::CLUSTER,
    groups::GroupsHandler::CLUSTER,
    <BridgedInfo as BridgedCH>::CLUSTER,
    ComelitThermostatHandler::CLUSTER,
];

// On/Off Plug-in Unit (0x010A, revision 2) is the closest standard Matter
// device type to "a controllable on/off appliance with an associated
// sensor reading" — Matter 1.5.1 has no dedicated Dehumidifier device
// type (verified directly against the pinned rs-matter's IDL; see the
// design spec). Declaring the endpoint as a Humidity Sensor instead would
// make most controllers treat it as a read-only sensor and hide the on/off
// control, defeating the point of this endpoint.
const DEV_TYPE_ON_OFF_PLUGIN_UNIT: DeviceType = DeviceType { dtype: 0x010A, drev: 2 };

static DEHUMIDIFIER_DEVICE_TYPES: [DeviceType; 2] = [DEV_TYPE_ON_OFF_PLUGIN_UNIT, DEV_TYPE_BRIDGED_NODE];
static DEHUMIDIFIER_CLUSTERS: [Cluster<'static>; 5] = [
    desc::DescHandler::CLUSTER,
    groups::GroupsHandler::CLUSTER,
    <BridgedInfo as BridgedCH>::CLUSTER,
    ComelitDehumidifierOnOffHandler::CLUSTER,
    ComelitHumidityMeasurementHandler::CLUSTER,
];

// Comelit doors and gates only take an "open" impulse: Door Lock is the Matter
// device type whose controls fit (unlock = open; it locks again by itself).
static DOOR_DEVICE_TYPES: [DeviceType; 2] = [DEV_TYPE_DOOR_LOCK, DEV_TYPE_BRIDGED_NODE];
static DOOR_CLUSTERS: [Cluster<'static>; 4] = [
    desc::DescHandler::CLUSTER,
    groups::GroupsHandler::CLUSTER,
    <BridgedInfo as BridgedCH>::CLUSTER,
    ComelitDoorLockHandler::CLUSTER,
];

// ── BridgedInfo ───────────────────────────────────────────────────────────────

/// Implements the Bridged Device Basic Information cluster for a single bridged light.
pub struct BridgedInfo {
    dataver: Dataver,
    label: String,
    unique_id: String,
}

impl BridgedInfo {
    pub fn new(dataver: Dataver, label: String, unique_id: String) -> Self {
        Self { dataver, label, unique_id }
    }
}

impl BridgedCH for BridgedInfo {
    const CLUSTER: Cluster<'static> = bridged_device_basic_information::FULL_CLUSTER
        .with_features(0)
        .with_attrs(with!(required; bridged_device_basic_information::AttributeId::NodeLabel))
        .with_cmds(with!());

    fn dataver(&self) -> u32 {
        self.dataver.get()
    }

    fn dataver_changed(&self) {
        self.dataver.changed();
    }

    fn node_label<P: TLVBuilderParent>(
        &self,
        _ctx: impl ReadContext,
        builder: Utf8StrBuilder<P>,
    ) -> Result<P, Error> {
        Ok(builder.set(&self.label)?)
    }

    fn reachable(&self, _ctx: impl ReadContext) -> Result<bool, Error> {
        Ok(true)
    }

    fn unique_id<P: TLVBuilderParent>(
        &self,
        _ctx: impl ReadContext,
        builder: Utf8StrBuilder<P>,
    ) -> Result<P, Error> {
        Ok(builder.set(&self.unique_id)?)
    }

    fn handle_keep_active(
        &self,
        _ctx: impl InvokeContext,
        _request: KeepActiveRequest<'_>,
    ) -> Result<(), Error> {
        Ok(())
    }
}

// ── LightEntry ────────────────────────────────────────────────────────────────

/// All handlers and shared state for a single bridged light endpoint.
pub struct LightEntry<'a> {
    pub ep_id: u16,
    pub on_off: ComelitLightHandler,
    pub desc: desc::DescHandler<'static>,
    pub groups: groups::GroupsHandler<'a>,
    pub bridged: BridgedInfo,
}

// ── CoveringEntry ─────────────────────────────────────────────────────────────

/// All handlers and shared state for a single bridged window-covering endpoint.
pub struct CoveringEntry<'a> {
    pub ep_id: u16,
    pub window_covering: ComelitCoveringHandler,
    pub desc: desc::DescHandler<'static>,
    pub groups: groups::GroupsHandler<'a>,
    pub bridged: BridgedInfo,
}

// ── ThermostatEntry ───────────────────────────────────────────────────────────

/// All handlers and shared state for a single bridged thermostat endpoint.
pub struct ThermostatEntry<'a> {
    pub ep_id: u16,
    pub thermostat: ComelitThermostatHandler,
    pub desc: desc::DescHandler<'static>,
    pub groups: groups::GroupsHandler<'a>,
    pub bridged: BridgedInfo,
}

// ── DehumidifierEntry ─────────────────────────────────────────────────────────

/// All handlers and shared state for a single bridged dehumidifier endpoint.
/// This is a separate endpoint from its parent thermostat's `ThermostatEntry`
/// — see the design spec for why (Comelit's dehumidifier runs alongside
/// cooling, not instead of it, so it cannot be folded into `SystemMode`).
pub struct DehumidifierEntry<'a> {
    pub ep_id: u16,
    pub on_off: ComelitDehumidifierOnOffHandler,
    pub humidity: ComelitHumidityMeasurementHandler,
    pub desc: desc::DescHandler<'static>,
    pub groups: groups::GroupsHandler<'a>,
    pub bridged: BridgedInfo,
}

/// All handlers and shared state for a single bridged door endpoint.
pub struct DoorEntry<'a> {
    pub ep_id: u16,
    pub door_lock: ComelitDoorLockHandler,
    pub desc: desc::DescHandler<'static>,
    pub groups: groups::GroupsHandler<'a>,
    pub bridged: BridgedInfo,
}

// ── BridgedEntry ──────────────────────────────────────────────────────────────

/// One bridged endpoint: a light, a window covering, a thermostat, a
/// dehumidifier or a door.
pub enum BridgedEntry<'a> {
    Light(LightEntry<'a>),
    WindowCovering(CoveringEntry<'a>),
    Thermostat(ThermostatEntry<'a>),
    Dehumidifier(DehumidifierEntry<'a>),
    Door(DoorEntry<'a>),
}

impl BridgedEntry<'_> {
    fn ep_id(&self) -> u16 {
        match self {
            BridgedEntry::Light(l) => l.ep_id,
            BridgedEntry::WindowCovering(c) => c.ep_id,
            BridgedEntry::Thermostat(t) => t.ep_id,
            BridgedEntry::Dehumidifier(d) => d.ep_id,
            BridgedEntry::Door(d) => d.ep_id,
        }
    }
}

// ── ComelitBridgeHandler ──────────────────────────────────────────────────────

/// Handles all non-root endpoints: aggregator (ep1) and bridged lights (ep2+).
pub struct ComelitBridgeHandler<'a> {
    agg_desc: desc::DescHandler<'static>,
    entries: Vec<BridgedEntry<'a>>,
}

impl<'a> ComelitBridgeHandler<'a> {
    pub fn new(agg_desc: desc::DescHandler<'static>, entries: Vec<BridgedEntry<'a>>) -> Self {
        Self { agg_desc, entries }
    }

    /// Recursive balanced select tree over boxed futures.
    fn select_all<'f>(
        mut futs: Vec<Pin<Box<dyn core::future::Future<Output = Result<(), Error>> + 'f>>>,
    ) -> Pin<Box<dyn core::future::Future<Output = Result<(), Error>> + 'f>> {
        match futs.len() {
            0 => Box::pin(core::future::pending()),
            1 => futs.pop().unwrap(),
            _ => {
                let mid = futs.len() / 2;
                let right = Self::select_all(futs.split_off(mid));
                let left = Self::select_all(futs);
                Box::pin(async move { select(left, right).coalesce().await })
            }
        }
    }
}

impl AsyncHandler for ComelitBridgeHandler<'_> {
    async fn read(
        &self,
        ctx: impl ReadContext,
        reply: impl ReadReply,
    ) -> Result<(), Error> {
        let ep_id = ctx.attr().endpoint_id;
        let cluster_id = ctx.attr().cluster_id;

        if ep_id == 1 {
            return DmAsync(desc::HandlerAdaptor(&self.agg_desc)).read(ctx, reply).await;
        }

        match self.entries.iter().find(|e| e.ep_id() == ep_id) {
            Some(BridgedEntry::Light(light)) => match cluster_id {
                c if c == desc::DescHandler::CLUSTER.id =>
                    DmAsync(desc::HandlerAdaptor(&light.desc)).read(ctx, reply).await,
                c if c == groups::GroupsHandler::CLUSTER.id =>
                    DmAsync(groups::HandlerAdaptor(&light.groups)).read(ctx, reply).await,
                c if c == bridged_device_basic_information::FULL_CLUSTER.id =>
                    DmAsync(bridged_device_basic_information::HandlerAdaptor(&light.bridged)).read(ctx, reply).await,
                c if c == ComelitLightHandler::CLUSTER.id =>
                    on_off_cluster::HandlerAsyncAdaptor(&light.on_off).read(ctx, reply).await,
                _ => Err(ErrorCode::ClusterNotFound.into()),
            },
            Some(BridgedEntry::WindowCovering(covering)) => match cluster_id {
                c if c == desc::DescHandler::CLUSTER.id =>
                    DmAsync(desc::HandlerAdaptor(&covering.desc)).read(ctx, reply).await,
                c if c == groups::GroupsHandler::CLUSTER.id =>
                    DmAsync(groups::HandlerAdaptor(&covering.groups)).read(ctx, reply).await,
                c if c == bridged_device_basic_information::FULL_CLUSTER.id =>
                    DmAsync(bridged_device_basic_information::HandlerAdaptor(&covering.bridged)).read(ctx, reply).await,
                c if c == ComelitCoveringHandler::CLUSTER.id =>
                    covering_cluster::HandlerAsyncAdaptor(&covering.window_covering).read(ctx, reply).await,
                _ => Err(ErrorCode::ClusterNotFound.into()),
            },
            Some(BridgedEntry::Thermostat(thermostat)) => match cluster_id {
                c if c == desc::DescHandler::CLUSTER.id =>
                    DmAsync(desc::HandlerAdaptor(&thermostat.desc)).read(ctx, reply).await,
                c if c == groups::GroupsHandler::CLUSTER.id =>
                    DmAsync(groups::HandlerAdaptor(&thermostat.groups)).read(ctx, reply).await,
                c if c == bridged_device_basic_information::FULL_CLUSTER.id =>
                    DmAsync(bridged_device_basic_information::HandlerAdaptor(&thermostat.bridged)).read(ctx, reply).await,
                c if c == ComelitThermostatHandler::CLUSTER.id =>
                    thermostat_cluster::HandlerAsyncAdaptor(&thermostat.thermostat).read(ctx, reply).await,
                _ => Err(ErrorCode::ClusterNotFound.into()),
            },
            Some(BridgedEntry::Dehumidifier(dehumidifier)) => match cluster_id {
                c if c == desc::DescHandler::CLUSTER.id =>
                    DmAsync(desc::HandlerAdaptor(&dehumidifier.desc)).read(ctx, reply).await,
                c if c == groups::GroupsHandler::CLUSTER.id =>
                    DmAsync(groups::HandlerAdaptor(&dehumidifier.groups)).read(ctx, reply).await,
                c if c == bridged_device_basic_information::FULL_CLUSTER.id =>
                    DmAsync(bridged_device_basic_information::HandlerAdaptor(&dehumidifier.bridged)).read(ctx, reply).await,
                c if c == ComelitDehumidifierOnOffHandler::CLUSTER.id =>
                    on_off_cluster::HandlerAsyncAdaptor(&dehumidifier.on_off).read(ctx, reply).await,
                c if c == ComelitHumidityMeasurementHandler::CLUSTER.id =>
                    humidity_cluster::HandlerAsyncAdaptor(&dehumidifier.humidity).read(ctx, reply).await,
                _ => Err(ErrorCode::ClusterNotFound.into()),
            },
            Some(BridgedEntry::Door(door)) => match cluster_id {
                c if c == desc::DescHandler::CLUSTER.id =>
                    DmAsync(desc::HandlerAdaptor(&door.desc)).read(ctx, reply).await,
                c if c == groups::GroupsHandler::CLUSTER.id =>
                    DmAsync(groups::HandlerAdaptor(&door.groups)).read(ctx, reply).await,
                c if c == bridged_device_basic_information::FULL_CLUSTER.id =>
                    DmAsync(bridged_device_basic_information::HandlerAdaptor(&door.bridged)).read(ctx, reply).await,
                c if c == ComelitDoorLockHandler::CLUSTER.id =>
                    door_lock_cluster::HandlerAsyncAdaptor(&door.door_lock).read(ctx, reply).await,
                _ => Err(ErrorCode::ClusterNotFound.into()),
            },
            None => Err(ErrorCode::EndpointNotFound.into()),
        }
    }

    async fn write(&self, ctx: impl WriteContext) -> Result<(), Error> {
        let ep_id = ctx.attr().endpoint_id;
        let cluster_id = ctx.attr().cluster_id;

        match self.entries.iter().find(|e| e.ep_id() == ep_id) {
            Some(BridgedEntry::Light(light)) => match cluster_id {
                c if c == ComelitLightHandler::CLUSTER.id =>
                    on_off_cluster::HandlerAsyncAdaptor(&light.on_off).write(ctx).await,
                _ => Err(ErrorCode::AttributeNotFound.into()),
            },
            Some(BridgedEntry::WindowCovering(covering)) => match cluster_id {
                c if c == ComelitCoveringHandler::CLUSTER.id =>
                    covering_cluster::HandlerAsyncAdaptor(&covering.window_covering).write(ctx).await,
                _ => Err(ErrorCode::AttributeNotFound.into()),
            },
            Some(BridgedEntry::Thermostat(thermostat)) => match cluster_id {
                c if c == ComelitThermostatHandler::CLUSTER.id =>
                    thermostat_cluster::HandlerAsyncAdaptor(&thermostat.thermostat).write(ctx).await,
                _ => Err(ErrorCode::AttributeNotFound.into()),
            },
            Some(BridgedEntry::Dehumidifier(dehumidifier)) => match cluster_id {
                c if c == ComelitDehumidifierOnOffHandler::CLUSTER.id =>
                    on_off_cluster::HandlerAsyncAdaptor(&dehumidifier.on_off).write(ctx).await,
                _ => Err(ErrorCode::AttributeNotFound.into()),
            },
            Some(BridgedEntry::Door(door)) => match cluster_id {
                c if c == ComelitDoorLockHandler::CLUSTER.id =>
                    door_lock_cluster::HandlerAsyncAdaptor(&door.door_lock).write(ctx).await,
                _ => Err(ErrorCode::AttributeNotFound.into()),
            },
            None => Err(ErrorCode::EndpointNotFound.into()),
        }
    }

    async fn invoke(
        &self,
        ctx: impl InvokeContext,
        reply: impl InvokeReply,
    ) -> Result<(), Error> {
        let ep_id = ctx.cmd().endpoint_id;
        let cluster_id = ctx.cmd().cluster_id;

        match self.entries.iter().find(|e| e.ep_id() == ep_id) {
            Some(BridgedEntry::Light(light)) => match cluster_id {
                c if c == ComelitLightHandler::CLUSTER.id =>
                    on_off_cluster::HandlerAsyncAdaptor(&light.on_off).invoke(ctx, reply).await,
                _ => Err(ErrorCode::CommandNotFound.into()),
            },
            Some(BridgedEntry::WindowCovering(covering)) => match cluster_id {
                c if c == ComelitCoveringHandler::CLUSTER.id =>
                    covering_cluster::HandlerAsyncAdaptor(&covering.window_covering).invoke(ctx, reply).await,
                _ => Err(ErrorCode::CommandNotFound.into()),
            },
            Some(BridgedEntry::Thermostat(thermostat)) => match cluster_id {
                c if c == ComelitThermostatHandler::CLUSTER.id =>
                    thermostat_cluster::HandlerAsyncAdaptor(&thermostat.thermostat).invoke(ctx, reply).await,
                _ => Err(ErrorCode::CommandNotFound.into()),
            },
            Some(BridgedEntry::Dehumidifier(dehumidifier)) => match cluster_id {
                c if c == ComelitDehumidifierOnOffHandler::CLUSTER.id =>
                    on_off_cluster::HandlerAsyncAdaptor(&dehumidifier.on_off).invoke(ctx, reply).await,
                _ => Err(ErrorCode::CommandNotFound.into()),
            },
            Some(BridgedEntry::Door(door)) => match cluster_id {
                c if c == ComelitDoorLockHandler::CLUSTER.id =>
                    door_lock_cluster::HandlerAsyncAdaptor(&door.door_lock).invoke(ctx, reply).await,
                _ => Err(ErrorCode::CommandNotFound.into()),
            },
            None => Err(ErrorCode::EndpointNotFound.into()),
        }
    }

    fn bump_dataver(&self, ctx: impl MatchContext) {
        let ep = ctx.endpt();
        let cl = ctx.cluster();

        if ep.map(|e| e == 1).unwrap_or(true) {
            if cl.map(|c| c == desc::DescHandler::CLUSTER.id).unwrap_or(true) {
                DescCH::dataver_changed(&self.agg_desc);
            }
        }

        for entry in &self.entries {
            if !ep.map(|e| e == entry.ep_id()).unwrap_or(true) {
                continue;
            }
            match entry {
                BridgedEntry::Light(light) => {
                    if cl.map(|c| c == desc::DescHandler::CLUSTER.id).unwrap_or(true) {
                        DescCH::dataver_changed(&light.desc);
                    }
                    if cl.map(|c| c == groups::GroupsHandler::CLUSTER.id).unwrap_or(true) {
                        GroupsCH::dataver_changed(&light.groups);
                    }
                    if cl.map(|c| c == bridged_device_basic_information::FULL_CLUSTER.id).unwrap_or(true) {
                        BridgedCH::dataver_changed(&light.bridged);
                    }
                    if cl.map(|c| c == ComelitLightHandler::CLUSTER.id).unwrap_or(true) {
                        on_off_cluster::HandlerAsyncAdaptor(&light.on_off).bump_dataver(&ctx);
                    }
                }
                BridgedEntry::WindowCovering(covering) => {
                    if cl.map(|c| c == desc::DescHandler::CLUSTER.id).unwrap_or(true) {
                        DescCH::dataver_changed(&covering.desc);
                    }
                    if cl.map(|c| c == groups::GroupsHandler::CLUSTER.id).unwrap_or(true) {
                        GroupsCH::dataver_changed(&covering.groups);
                    }
                    if cl.map(|c| c == bridged_device_basic_information::FULL_CLUSTER.id).unwrap_or(true) {
                        BridgedCH::dataver_changed(&covering.bridged);
                    }
                    if cl.map(|c| c == ComelitCoveringHandler::CLUSTER.id).unwrap_or(true) {
                        covering_cluster::HandlerAsyncAdaptor(&covering.window_covering).bump_dataver(&ctx);
                    }
                }
                BridgedEntry::Thermostat(thermostat) => {
                    if cl.map(|c| c == desc::DescHandler::CLUSTER.id).unwrap_or(true) {
                        DescCH::dataver_changed(&thermostat.desc);
                    }
                    if cl.map(|c| c == groups::GroupsHandler::CLUSTER.id).unwrap_or(true) {
                        GroupsCH::dataver_changed(&thermostat.groups);
                    }
                    if cl.map(|c| c == bridged_device_basic_information::FULL_CLUSTER.id).unwrap_or(true) {
                        BridgedCH::dataver_changed(&thermostat.bridged);
                    }
                    if cl.map(|c| c == ComelitThermostatHandler::CLUSTER.id).unwrap_or(true) {
                        thermostat_cluster::HandlerAsyncAdaptor(&thermostat.thermostat).bump_dataver(&ctx);
                    }
                }
                BridgedEntry::Dehumidifier(dehumidifier) => {
                    if cl.map(|c| c == desc::DescHandler::CLUSTER.id).unwrap_or(true) {
                        DescCH::dataver_changed(&dehumidifier.desc);
                    }
                    if cl.map(|c| c == groups::GroupsHandler::CLUSTER.id).unwrap_or(true) {
                        GroupsCH::dataver_changed(&dehumidifier.groups);
                    }
                    if cl.map(|c| c == bridged_device_basic_information::FULL_CLUSTER.id).unwrap_or(true) {
                        BridgedCH::dataver_changed(&dehumidifier.bridged);
                    }
                    if cl.map(|c| c == ComelitDehumidifierOnOffHandler::CLUSTER.id).unwrap_or(true) {
                        on_off_cluster::HandlerAsyncAdaptor(&dehumidifier.on_off).bump_dataver(&ctx);
                    }
                    if cl.map(|c| c == ComelitHumidityMeasurementHandler::CLUSTER.id).unwrap_or(true) {
                        humidity_cluster::HandlerAsyncAdaptor(&dehumidifier.humidity).bump_dataver(&ctx);
                    }
                }
                BridgedEntry::Door(door) => {
                    if cl.map(|c| c == desc::DescHandler::CLUSTER.id).unwrap_or(true) {
                        DescCH::dataver_changed(&door.desc);
                    }
                    if cl.map(|c| c == groups::GroupsHandler::CLUSTER.id).unwrap_or(true) {
                        GroupsCH::dataver_changed(&door.groups);
                    }
                    if cl.map(|c| c == bridged_device_basic_information::FULL_CLUSTER.id).unwrap_or(true) {
                        BridgedCH::dataver_changed(&door.bridged);
                    }
                    if cl.map(|c| c == ComelitDoorLockHandler::CLUSTER.id).unwrap_or(true) {
                        door_lock_cluster::HandlerAsyncAdaptor(&door.door_lock).bump_dataver(&ctx);
                    }
                }
            }
        }
    }

    async fn run(&self, ctx: impl HandlerContext) -> Result<(), Error> {
        type DynFut<'a> = Pin<Box<dyn core::future::Future<Output = Result<(), Error>> + 'a>>;
        let futs: Vec<DynFut<'_>> = self
            .entries
            .iter()
            .map(|entry| match entry {
                BridgedEntry::Light(light) => Box::pin(light.on_off.run(&ctx)) as DynFut<'_>,
                BridgedEntry::WindowCovering(covering) => {
                    Box::pin(covering.window_covering.run(&ctx)) as DynFut<'_>
                }
                BridgedEntry::Thermostat(t) => Box::pin(t.thermostat.run(&ctx)) as DynFut<'_>,
                BridgedEntry::Dehumidifier(d) => Box::pin(d.on_off.run(&ctx)) as DynFut<'_>,
                BridgedEntry::Door(d) => Box::pin(d.door_lock.run(&ctx)) as DynFut<'_>,
            })
            .collect();

        if futs.is_empty() {
            core::future::pending::<Result<(), Error>>().await
        } else {
            Self::select_all(futs).await
        }
    }
}

// ── BridgeMetadata ────────────────────────────────────────────────────────────

/// `Metadata` backed by a runtime-built endpoint list.
pub struct BridgeMetadata {
    endpoints: Vec<Endpoint<'static>>,
}

impl BridgeMetadata {
    pub fn new(entries: &[BridgedEntry<'_>]) -> Self {
        let mut endpoints = vec![
            ROOT_EP,
            Endpoint::new(1, &AGG_DEVICE_TYPES, &AGG_CLUSTERS),
        ];
        for entry in entries {
            match entry {
                BridgedEntry::Light(light) => {
                    endpoints.push(Endpoint::new(light.ep_id, &LIGHT_DEVICE_TYPES, &LIGHT_CLUSTERS));
                }
                BridgedEntry::WindowCovering(covering) => {
                    endpoints.push(Endpoint::new(covering.ep_id, &COVERING_DEVICE_TYPES, &COVERING_CLUSTERS));
                }
                BridgedEntry::Thermostat(thermostat) => {
                    endpoints.push(Endpoint::new(thermostat.ep_id, &THERMOSTAT_DEVICE_TYPES, &THERMOSTAT_CLUSTERS));
                }
                BridgedEntry::Dehumidifier(dehumidifier) => {
                    endpoints.push(Endpoint::new(dehumidifier.ep_id, &DEHUMIDIFIER_DEVICE_TYPES, &DEHUMIDIFIER_CLUSTERS));
                }
                BridgedEntry::Door(door) => {
                    endpoints.push(Endpoint::new(door.ep_id, &DOOR_DEVICE_TYPES, &DOOR_CLUSTERS));
                }
            }
        }
        Self { endpoints }
    }
}

impl Metadata for BridgeMetadata {
    fn access<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&Node<'_>) -> R,
    {
        f(&Node { endpoints: &self.endpoints })
    }
}
