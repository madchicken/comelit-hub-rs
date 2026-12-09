use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};

use async_trait::async_trait;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use log::{info, warn};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::oneshot;

use rs_matter::dm::clusters::decl::on_off::{
    self as on_off_cluster, ClusterAsyncHandler, Feature, OffWithEffectRequest,
    OnOffControlBitmap, OnWithTimedOffRequest, StartUpOnOffEnum,
};
use rs_matter::dm::{Cluster, Dataver, HandlerContext, InvokeContext, ReadContext, WriteContext};
use rs_matter::error::{Error, ErrorCode};
use rs_matter::tlv::Nullable;
use rs_matter::with;

use comelit_client_rs::{DeviceStatus, HomeDeviceData, StatusUpdate};

/// Command sent from the Matter cluster handler to the tokio MQTT executor.
/// `reply` carries the real hub outcome back, so a failed toggle reaches the
/// Matter controller as a failure instead of a silent success.
pub struct MqttCommand {
    pub device_id: String,
    pub on: bool,
    pub reply: oneshot::Sender<Result<(), String>>,
}

/// State shared between the Matter server and the Comelit MQTT client.
pub struct LightState {
    pub ep_id: u16,
    pub device_id: String,
    pub on: AtomicBool,
    /// Signal fired when the MQTT client receives a state update for this light.
    pub signal: Signal<CriticalSectionRawMutex, ()>,
    /// Channel to request a toggle via MQTT (from Matter → tokio).
    pub cmd_tx: UnboundedSender<MqttCommand>,
}

impl LightState {
    pub fn new(
        ep_id: u16,
        device_id: String,
        initial_on: bool,
        cmd_tx: UnboundedSender<MqttCommand>,
    ) -> Self {
        Self {
            ep_id,
            device_id,
            on: AtomicBool::new(initial_on),
            signal: Signal::new(),
            cmd_tx,
        }
    }
}

/// Implements the `OnOff` cluster (with the `LIGHTING` feature the On/Off
/// Light device type requires) for one bridged Comelit light.
///
/// Implemented directly on `ClusterAsyncHandler` rather than through
/// rs-matter's `OnOffHandler` + `OnOffHooks`: since rs-matter 0.5 that
/// handler owns and persists the `OnOff` attribute and, on startup, pushes the
/// persisted value back to the device through the synchronous
/// `OnOffHooks::set_on_off`. For a bridge the hub is the source of truth, so
/// that would flip real lights on every bridge restart (and the synchronous
/// hook cannot report a hub failure either). Here every read comes from the
/// hub-fed `LightState`, and every command awaits the hub's answer.
///
/// `OnTime` / `OffWaitTime` / `StartUpOnOff` are mandatory under `LIGHTING`
/// but have no Comelit counterpart: the two timers are stored and read back,
/// `StartUpOnOff` stays null (the hub decides what a light does on power-up),
/// and `OnWithTimedOff` switches the light on without scheduling the off.
pub struct ComelitLightHandler {
    dataver: Dataver,
    state: Arc<LightState>,
    on_time: AtomicU16,
    off_wait_time: AtomicU16,
}

impl ComelitLightHandler {
    pub fn new(dataver: Dataver, state: Arc<LightState>) -> Self {
        Self {
            dataver,
            state,
            on_time: AtomicU16::new(0),
            off_wait_time: AtomicU16::new(0),
        }
    }

    async fn switch(&self, on: bool) -> Result<(), Error> {
        let (reply, rx) = oneshot::channel();
        self.state
            .cmd_tx
            .send(MqttCommand {
                device_id: self.state.device_id.clone(),
                on,
                reply,
            })
            .map_err(|_| {
                warn!("light {}: MQTT executor is gone", self.state.device_id);
                Error::from(ErrorCode::Failure)
            })?;

        match rx.await {
            Ok(Ok(())) => {
                info!(
                    "Matter → MQTT: {} {}",
                    self.state.device_id,
                    if on { "ON" } else { "OFF" }
                );
                // The MQTT push will confirm it, but report the new state to
                // subscribers right away rather than after the round-trip.
                if self.state.on.swap(on, Ordering::AcqRel) != on {
                    self.state.signal.signal(());
                }
                Ok(())
            }
            Ok(Err(e)) => {
                warn!("toggle {} failed: {e}", self.state.device_id);
                Err(ErrorCode::Failure.into())
            }
            Err(_) => {
                warn!("light {}: MQTT executor dropped the reply", self.state.device_id);
                Err(ErrorCode::Failure.into())
            }
        }
    }
}

impl ClusterAsyncHandler for ComelitLightHandler {
    const CLUSTER: Cluster<'static> = on_off_cluster::FULL_CLUSTER
        .with_revision(6)
        .with_features(Feature::LIGHTING.bits())
        .with_attrs(with!(
            required;
            on_off_cluster::AttributeId::OnOff
                | on_off_cluster::AttributeId::GlobalSceneControl
                | on_off_cluster::AttributeId::OnTime
                | on_off_cluster::AttributeId::OffWaitTime
                | on_off_cluster::AttributeId::StartUpOnOff
        ))
        .with_cmds(with!(
            on_off_cluster::CommandId::Off
                | on_off_cluster::CommandId::On
                | on_off_cluster::CommandId::Toggle
                | on_off_cluster::CommandId::OffWithEffect
                | on_off_cluster::CommandId::OnWithRecallGlobalScene
                | on_off_cluster::CommandId::OnWithTimedOff
        ));

    fn dataver(&self) -> u32 {
        self.dataver.get()
    }

    fn dataver_changed(&self) {
        self.dataver.changed();
    }

    /// Pushes MQTT-driven state changes to Matter subscriptions immediately.
    async fn run(&self, ctx: impl HandlerContext) -> Result<(), Error> {
        loop {
            self.state.signal.wait().await;
            ctx.notify_cluster_changed(self.state.ep_id, Self::CLUSTER.id);
        }
    }

    async fn on_off(&self, _ctx: impl ReadContext) -> Result<bool, Error> {
        Ok(self.state.on.load(Ordering::Relaxed))
    }

    async fn global_scene_control(&self, _ctx: impl ReadContext) -> Result<bool, Error> {
        Ok(true)
    }

    async fn on_time(&self, _ctx: impl ReadContext) -> Result<u16, Error> {
        Ok(self.on_time.load(Ordering::Relaxed))
    }

    async fn off_wait_time(&self, _ctx: impl ReadContext) -> Result<u16, Error> {
        Ok(self.off_wait_time.load(Ordering::Relaxed))
    }

    async fn start_up_on_off(
        &self,
        _ctx: impl ReadContext,
    ) -> Result<Nullable<StartUpOnOffEnum>, Error> {
        Ok(Nullable::none())
    }

    async fn set_on_time(&self, _ctx: impl WriteContext, value: u16) -> Result<(), Error> {
        self.on_time.store(value, Ordering::Relaxed);
        Ok(())
    }

    async fn set_off_wait_time(&self, _ctx: impl WriteContext, value: u16) -> Result<(), Error> {
        self.off_wait_time.store(value, Ordering::Relaxed);
        Ok(())
    }

    async fn set_start_up_on_off(
        &self,
        _ctx: impl WriteContext,
        _value: Nullable<StartUpOnOffEnum>,
    ) -> Result<(), Error> {
        // The power-up behaviour belongs to the hub; accept the write as a
        // no-op so controllers that set it during setup don't fail.
        Ok(())
    }

    async fn handle_off(&self, _ctx: impl InvokeContext) -> Result<(), Error> {
        self.switch(false).await
    }

    async fn handle_on(&self, _ctx: impl InvokeContext) -> Result<(), Error> {
        self.switch(true).await
    }

    async fn handle_toggle(&self, _ctx: impl InvokeContext) -> Result<(), Error> {
        let on = self.state.on.load(Ordering::Relaxed);
        self.switch(!on).await
    }

    async fn handle_off_with_effect(
        &self,
        _ctx: impl InvokeContext,
        _request: OffWithEffectRequest<'_>,
    ) -> Result<(), Error> {
        // No effects on a Comelit relay: just switch off.
        self.switch(false).await
    }

    async fn handle_on_with_recall_global_scene(
        &self,
        _ctx: impl InvokeContext,
    ) -> Result<(), Error> {
        self.switch(true).await
    }

    async fn handle_on_with_timed_off(
        &self,
        _ctx: impl InvokeContext,
        request: OnWithTimedOffRequest<'_>,
    ) -> Result<(), Error> {
        let control = request.on_off_control()?;
        if control.contains(OnOffControlBitmap::ACCEPT_ONLY_WHEN_ON)
            && !self.state.on.load(Ordering::Relaxed)
        {
            return Ok(());
        }
        self.switch(true).await
    }
}

/// Receives MQTT push-updates for all bridged lights and propagates them to their `LightState`.
pub struct MultiLightObserver {
    pub states: Vec<Arc<LightState>>,
}

#[async_trait]
impl StatusUpdate for MultiLightObserver {
    async fn status_update(&self, device: &HomeDeviceData) {
        if let HomeDeviceData::Light(data) = device {
            if let Some(state) = self.states.iter().find(|s| s.device_id == data.id) {
                let is_on = data.status.as_ref().map(|s| s == &DeviceStatus::On).unwrap_or(false);
                let was_on = state.on.swap(is_on, Ordering::AcqRel);
                if was_on != is_on {
                    info!(
                        "MQTT → Matter ep{}: {} {}",
                        state.ep_id,
                        data.id,
                        if is_on { "ON" } else { "OFF" }
                    );
                    state.signal.signal(());
                }
            }
        }
    }
}
