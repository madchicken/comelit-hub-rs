use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use log::{info, warn};
use tokio::runtime::Handle;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::oneshot;

use rs_matter::dm::clusters::decl::door_lock::{
    self as door_lock_cluster, ClearCredentialRequest, ClearHolidayScheduleRequest,
    ClearUserRequest, ClearWeekDayScheduleRequest, ClearYearDayScheduleRequest,
    ClusterAsyncHandler, DlLockState, DlLockType, DlSupportedOperatingModes,
    GetCredentialStatusRequest, GetCredentialStatusResponseBuilder, GetHolidayScheduleRequest,
    GetHolidayScheduleResponseBuilder, GetUserRequest, GetUserResponseBuilder,
    GetWeekDayScheduleRequest, GetWeekDayScheduleResponseBuilder, GetYearDayScheduleRequest,
    GetYearDayScheduleResponseBuilder, LockDoorRequest, OperatingModeEnum,
    SetAliroReaderConfigRequest, SetCredentialRequest, SetCredentialResponseBuilder,
    SetHolidayScheduleRequest, SetUserRequest, SetWeekDayScheduleRequest,
    SetYearDayScheduleRequest, UnboltDoorRequest, UnlockDoorRequest, UnlockWithTimeoutRequest,
};
use rs_matter::dm::{Cluster, Dataver, HandlerContext, InvokeContext, ReadContext, WriteContext};
use rs_matter::error::{Error, ErrorCode};
use rs_matter::tlv::{Nullable, TLVBuilderParent};
use rs_matter::with;

use comelit_client_rs::{DeviceStatus, HomeDeviceData, StatusUpdate};

use crate::light::MqttCommand;

/// State shared between the Matter server and the Comelit MQTT client for one
/// door (gate, door strike) of the hub's external devices.
///
/// The hub only takes an "open" impulse and doesn't report when the door is
/// closed again, so, as the HAP bridge does, the door is kept unlocked for the
/// time it takes to open, stay open and close (`door` settings) and then goes
/// back to locked by itself.
pub struct DoorMatterState {
    pub ep_id: u16,
    pub device_id: String,
    unlocked: AtomicBool,
    operating_mode: AtomicU8,
    /// Bumped by every unlock: a relock timer only applies to its own unlock.
    generation: AtomicU64,
    relock_after: Duration,
    /// The tokio runtime the relock timers run on (the Matter thread has none).
    runtime: Handle,
    pub signal: Signal<CriticalSectionRawMutex, ()>,
    cmd_tx: UnboundedSender<MqttCommand>,
}

impl DoorMatterState {
    pub fn new(
        ep_id: u16,
        device_id: String,
        initial_unlocked: bool,
        relock_after: Duration,
        runtime: Handle,
        cmd_tx: UnboundedSender<MqttCommand>,
    ) -> Arc<Self> {
        let state = Arc::new(Self {
            ep_id,
            device_id,
            unlocked: AtomicBool::new(false),
            operating_mode: AtomicU8::new(OperatingModeEnum::Normal as u8),
            generation: AtomicU64::new(0),
            relock_after,
            runtime,
            signal: Signal::new(),
            cmd_tx,
        });
        if initial_unlocked {
            state.set_unlocked();
        }
        state
    }

    fn is_unlocked(&self) -> bool {
        self.unlocked.load(Ordering::Acquire)
    }

    /// Marks the door unlocked and schedules it to lock again.
    fn set_unlocked(self: &Arc<Self>) {
        let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        if !self.unlocked.swap(true, Ordering::AcqRel) {
            self.signal.signal(());
        }
        let state = self.clone();
        self.runtime.spawn(async move {
            tokio::time::sleep(state.relock_after).await;
            if state.generation.load(Ordering::Acquire) == generation {
                info!("Door {} is closed", state.device_id);
                state.set_locked();
            }
        });
    }

    fn set_locked(&self) {
        if self.unlocked.swap(false, Ordering::AcqRel) {
            self.signal.signal(());
        }
    }
}

/// Implements the `DoorLock` cluster for one bridged Comelit door: "unlock"
/// sends the hub the open impulse, "lock" does nothing (the door closes by
/// itself). No users, credentials or schedules: none of the optional features.
pub struct ComelitDoorLockHandler {
    dataver: Dataver,
    state: Arc<DoorMatterState>,
}

impl ComelitDoorLockHandler {
    pub fn new(dataver: Dataver, state: Arc<DoorMatterState>) -> Self {
        Self { dataver, state }
    }

    async fn open(&self) -> Result<(), Error> {
        let id = &self.state.device_id;
        if self.state.operating_mode.load(Ordering::Relaxed)
            == OperatingModeEnum::NoRemoteLockUnlock as u8
        {
            warn!("Door {id}: remote unlock disabled by the operating mode");
            return Err(ErrorCode::Failure.into());
        }
        if self.state.is_unlocked() {
            // hap-rs had the same problem: don't send the impulse again while
            // the door is still open from the previous one.
            info!("Door {id} is already open, no action taken");
            return Ok(());
        }

        let (reply, rx) = oneshot::channel();
        self.state
            .cmd_tx
            .send(MqttCommand {
                device_id: id.clone(),
                on: true,
                reply,
            })
            .map_err(|_| {
                warn!("door {id}: MQTT executor is gone");
                Error::from(ErrorCode::Failure)
            })?;

        match rx.await {
            Ok(Ok(())) => {
                info!("Matter → MQTT: door {id} opened");
                self.state.set_unlocked();
                Ok(())
            }
            Ok(Err(e)) => {
                warn!("opening door {id} failed: {e}");
                Err(ErrorCode::Failure.into())
            }
            Err(_) => {
                warn!("door {id}: MQTT executor dropped the reply");
                Err(ErrorCode::Failure.into())
            }
        }
    }
}

impl ClusterAsyncHandler for ComelitDoorLockHandler {
    const CLUSTER: Cluster<'static> = door_lock_cluster::FULL_CLUSTER
        .with_features(0)
        .with_attrs(with!(
            required;
            door_lock_cluster::AttributeId::LockState
                | door_lock_cluster::AttributeId::LockType
                | door_lock_cluster::AttributeId::ActuatorEnabled
                | door_lock_cluster::AttributeId::OperatingMode
                | door_lock_cluster::AttributeId::SupportedOperatingModes
        ))
        .with_cmds(with!(
            door_lock_cluster::CommandId::LockDoor | door_lock_cluster::CommandId::UnlockDoor
        ))
        .with_events(with!());

    fn dataver(&self) -> u32 {
        self.dataver.get()
    }

    fn dataver_changed(&self) {
        self.dataver.changed();
    }

    async fn run(&self, ctx: impl HandlerContext) -> Result<(), Error> {
        loop {
            self.state.signal.wait().await;
            ctx.notify_cluster_changed(self.state.ep_id, Self::CLUSTER.id);
        }
    }

    async fn lock_state(&self, _ctx: impl ReadContext) -> Result<Nullable<DlLockState>, Error> {
        Ok(Nullable::some(if self.state.is_unlocked() {
            DlLockState::Unlocked
        } else {
            DlLockState::Locked
        }))
    }

    async fn lock_type(&self, _ctx: impl ReadContext) -> Result<DlLockType, Error> {
        Ok(DlLockType::Other)
    }

    async fn actuator_enabled(&self, _ctx: impl ReadContext) -> Result<bool, Error> {
        Ok(true)
    }

    async fn operating_mode(&self, _ctx: impl ReadContext) -> Result<OperatingModeEnum, Error> {
        Ok(
            if self.state.operating_mode.load(Ordering::Relaxed)
                == OperatingModeEnum::NoRemoteLockUnlock as u8
            {
                OperatingModeEnum::NoRemoteLockUnlock
            } else {
                OperatingModeEnum::Normal
            },
        )
    }

    async fn supported_operating_modes(
        &self,
        _ctx: impl ReadContext,
    ) -> Result<DlSupportedOperatingModes, Error> {
        // Inverted bitmap: a cleared bit marks a supported mode. Normal and
        // NoRemoteLockUnlock are the two the spec makes mandatory.
        Ok(DlSupportedOperatingModes::from_bits_retain(
            !(DlSupportedOperatingModes::NORMAL.bits()
                | DlSupportedOperatingModes::NO_REMOTE_LOCK_UNLOCK.bits()),
        ))
    }

    async fn set_operating_mode(
        &self,
        _ctx: impl WriteContext,
        value: OperatingModeEnum,
    ) -> Result<(), Error> {
        match value {
            OperatingModeEnum::Normal | OperatingModeEnum::NoRemoteLockUnlock => {
                self.state.operating_mode.store(value as u8, Ordering::Relaxed);
                self.dataver_changed();
                Ok(())
            }
            _ => Err(ErrorCode::ConstraintError.into()),
        }
    }

    async fn handle_lock_door(
        &self,
        _ctx: impl InvokeContext,
        _request: LockDoorRequest<'_>,
    ) -> Result<(), Error> {
        // The door closes and locks by itself; nothing to send to the hub.
        Ok(())
    }

    async fn handle_unlock_door(
        &self,
        _ctx: impl InvokeContext,
        _request: UnlockDoorRequest<'_>,
    ) -> Result<(), Error> {
        self.open().await
    }

    // Commands of features this lock doesn't declare: never dispatched, as
    // they aren't in `CLUSTER`.

    async fn handle_unlock_with_timeout(
        &self,
        _ctx: impl InvokeContext,
        _request: UnlockWithTimeoutRequest<'_>,
    ) -> Result<(), Error> {
        Err(ErrorCode::CommandNotFound.into())
    }

    async fn handle_set_week_day_schedule(
        &self,
        _ctx: impl InvokeContext,
        _request: SetWeekDayScheduleRequest<'_>,
    ) -> Result<(), Error> {
        Err(ErrorCode::CommandNotFound.into())
    }

    async fn handle_get_week_day_schedule<P: TLVBuilderParent>(
        &self,
        _ctx: impl InvokeContext,
        _request: GetWeekDayScheduleRequest<'_>,
        _response: GetWeekDayScheduleResponseBuilder<P>,
    ) -> Result<P, Error> {
        Err(ErrorCode::CommandNotFound.into())
    }

    async fn handle_clear_week_day_schedule(
        &self,
        _ctx: impl InvokeContext,
        _request: ClearWeekDayScheduleRequest<'_>,
    ) -> Result<(), Error> {
        Err(ErrorCode::CommandNotFound.into())
    }

    async fn handle_set_year_day_schedule(
        &self,
        _ctx: impl InvokeContext,
        _request: SetYearDayScheduleRequest<'_>,
    ) -> Result<(), Error> {
        Err(ErrorCode::CommandNotFound.into())
    }

    async fn handle_get_year_day_schedule<P: TLVBuilderParent>(
        &self,
        _ctx: impl InvokeContext,
        _request: GetYearDayScheduleRequest<'_>,
        _response: GetYearDayScheduleResponseBuilder<P>,
    ) -> Result<P, Error> {
        Err(ErrorCode::CommandNotFound.into())
    }

    async fn handle_clear_year_day_schedule(
        &self,
        _ctx: impl InvokeContext,
        _request: ClearYearDayScheduleRequest<'_>,
    ) -> Result<(), Error> {
        Err(ErrorCode::CommandNotFound.into())
    }

    async fn handle_set_holiday_schedule(
        &self,
        _ctx: impl InvokeContext,
        _request: SetHolidayScheduleRequest<'_>,
    ) -> Result<(), Error> {
        Err(ErrorCode::CommandNotFound.into())
    }

    async fn handle_get_holiday_schedule<P: TLVBuilderParent>(
        &self,
        _ctx: impl InvokeContext,
        _request: GetHolidayScheduleRequest<'_>,
        _response: GetHolidayScheduleResponseBuilder<P>,
    ) -> Result<P, Error> {
        Err(ErrorCode::CommandNotFound.into())
    }

    async fn handle_clear_holiday_schedule(
        &self,
        _ctx: impl InvokeContext,
        _request: ClearHolidayScheduleRequest<'_>,
    ) -> Result<(), Error> {
        Err(ErrorCode::CommandNotFound.into())
    }

    async fn handle_set_user(
        &self,
        _ctx: impl InvokeContext,
        _request: SetUserRequest<'_>,
    ) -> Result<(), Error> {
        Err(ErrorCode::CommandNotFound.into())
    }

    async fn handle_get_user<P: TLVBuilderParent>(
        &self,
        _ctx: impl InvokeContext,
        _request: GetUserRequest<'_>,
        _response: GetUserResponseBuilder<P>,
    ) -> Result<P, Error> {
        Err(ErrorCode::CommandNotFound.into())
    }

    async fn handle_clear_user(
        &self,
        _ctx: impl InvokeContext,
        _request: ClearUserRequest<'_>,
    ) -> Result<(), Error> {
        Err(ErrorCode::CommandNotFound.into())
    }

    async fn handle_set_credential<P: TLVBuilderParent>(
        &self,
        _ctx: impl InvokeContext,
        _request: SetCredentialRequest<'_>,
        _response: SetCredentialResponseBuilder<P>,
    ) -> Result<P, Error> {
        Err(ErrorCode::CommandNotFound.into())
    }

    async fn handle_get_credential_status<P: TLVBuilderParent>(
        &self,
        _ctx: impl InvokeContext,
        _request: GetCredentialStatusRequest<'_>,
        _response: GetCredentialStatusResponseBuilder<P>,
    ) -> Result<P, Error> {
        Err(ErrorCode::CommandNotFound.into())
    }

    async fn handle_clear_credential(
        &self,
        _ctx: impl InvokeContext,
        _request: ClearCredentialRequest<'_>,
    ) -> Result<(), Error> {
        Err(ErrorCode::CommandNotFound.into())
    }

    async fn handle_unbolt_door(
        &self,
        _ctx: impl InvokeContext,
        _request: UnboltDoorRequest<'_>,
    ) -> Result<(), Error> {
        Err(ErrorCode::CommandNotFound.into())
    }

    async fn handle_set_aliro_reader_config(
        &self,
        _ctx: impl InvokeContext,
        _request: SetAliroReaderConfigRequest<'_>,
    ) -> Result<(), Error> {
        Err(ErrorCode::CommandNotFound.into())
    }

    async fn handle_clear_aliro_reader_config(&self, _ctx: impl InvokeContext) -> Result<(), Error> {
        Err(ErrorCode::CommandNotFound.into())
    }
}

/// Whether a hub status means the door is open (as the HAP bridge reads it).
pub fn is_open(status: Option<&DeviceStatus>) -> bool {
    matches!(status, Some(DeviceStatus::On) | Some(DeviceStatus::Running))
}

/// Receives MQTT push-updates for all bridged doors.
///
/// An "open" status starts the same unlocked period as a Matter unlock (the
/// door was opened from the hub, the app or the intercom). An "off" status is
/// ignored: the hub reports the impulse relay going back to rest right after
/// the impulse, while the door itself is still open.
pub struct MultiDoorObserver {
    pub states: Vec<Arc<DoorMatterState>>,
}

#[async_trait]
impl StatusUpdate for MultiDoorObserver {
    async fn status_update(&self, device: &HomeDeviceData) {
        if let HomeDeviceData::Door(data) = device
            && let Some(state) = self.states.iter().find(|s| s.device_id == data.id)
            && is_open(data.status.as_ref())
            && !state.is_unlocked()
        {
            info!("MQTT → Matter ep{}: door {} opened", state.ep_id, data.id);
            state.set_unlocked();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(relock_after: Duration) -> Arc<DoorMatterState> {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        DoorMatterState::new(10, "DOOR#1".into(), false, relock_after, Handle::current(), tx)
    }

    #[tokio::test(start_paused = true)]
    async fn unlock_relocks_after_the_configured_time() {
        let s = state(Duration::from_secs(180));
        s.set_unlocked();
        assert!(s.is_unlocked());
        tokio::time::sleep(Duration::from_secs(179)).await;
        assert!(s.is_unlocked());
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(!s.is_unlocked());
    }

    #[tokio::test(start_paused = true)]
    async fn a_new_unlock_restarts_the_period() {
        let s = state(Duration::from_secs(100));
        s.set_unlocked();
        tokio::time::sleep(Duration::from_secs(60)).await;
        s.set_unlocked();
        // The first timer fires at 100s but belongs to the old unlock.
        tokio::time::sleep(Duration::from_secs(50)).await;
        assert!(s.is_unlocked());
        // The second one, at 160s, locks it.
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert!(!s.is_unlocked());
    }

    #[test]
    fn hub_status_mapping() {
        assert!(is_open(Some(&DeviceStatus::On)));
        assert!(is_open(Some(&DeviceStatus::Running)));
        assert!(!is_open(Some(&DeviceStatus::Off)));
        assert!(!is_open(None));
    }
}
