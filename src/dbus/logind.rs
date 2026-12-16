use std::{collections::HashMap, os::fd::OwnedFd, time::Duration};

use anyhow::{Context, Result};
use calloop::{
    InsertError, LoopHandle,
    stream::StreamSource,
    timer::{TimeoutAction, Timer},
};
use cosmic_login1_zbus::{
    manager::{InhibitType::HandleLidSwitch, ManagerProxy},
    session::SessionProxy,
};

use crate::{
    shell::SessionLock,
    state::{Common, State},
    wayland::handlers::session_lock::cancel_grabs,
};

/// WMDE: how long the lock client has to take over the compositor's blank lock before the
/// compositor logs that no lock client answered. See `session_lock_task`.
const LOCK_CLIENT_GRACE: Duration = Duration::from_secs(3);

/// WMDE: a lock with no client is the compositor's own blank, see `session_lock_task`.
fn is_own_blank(lock: Option<&SessionLock>) -> bool {
    lock.is_some_and(|lock| lock.ext_session_lock.is_none())
}

pub fn inhibit_lid(common: &Common) -> Result<OwnedFd> {
    let fd = zbus::block_on(async {
        let conn = common.dbus_state.system_conn().await?;
        let manager = ManagerProxy::new(conn).await?;
        manager
            .inhibit(
                HandleLidSwitch,
                "wmde-comp",
                "External output connected",
                "block",
            )
            .await
    })?;

    Ok(fd.into())
}

pub fn lid_closed(common: &Common) -> Result<bool> {
    zbus::block_on(async {
        let conn = common.dbus_state.system_conn().await?;
        let manager = ManagerProxy::new(conn).await?;
        manager
            .lid_closed()
            .await
            .context("Failed to talk to logind")
    })
}

/// WMDE: last-resort screen lock.
///
/// Locking is normally a client's job: `loginctl lock-session` makes logind emit Lock, the
/// wmde-greeter locker hears it and drives ext-session-lock. If that client is missing or
/// dead, nothing at all used to happen - the user asked for a lock, got no error and no lock,
/// and their screen stayed open. That silence is the thing this closes.
///
/// So the compositor listens for the same signal and, only when no lock is held, locks the
/// session itself with no client attached. Everything needed for that already exists, and all
/// of it keys off `shell.session_lock`: `render_input_order` then yields `Stage::SessionLock`
/// and, besides it, only layer surfaces marked through `cosmic-session-lock-layer-v1`, which no
/// client can mark because that global is hidden from every client (`State::new`). So the
/// output renders empty (`session_lock_elements` has no surface to draw) and
/// `State::surface_under`, which walks the same order, has nothing to hand pointer input to;
/// `update_focus_target` gives keyboard focus to a lock surface only, here to nothing at all,
/// and `focus_target_is_valid` rejects any other target `Common::refresh_focus` finds still
/// set; and `cancel_grabs` below drops the seat grabs, which sit in front of all of that.
///
/// It is a blank screen and nothing more - there is no client, so there is nothing to type a
/// password into. Getting back in means `loginctl unlock-session` from a VT. That is a poor
/// experience and it is meant to be: it only ever happens on a broken install, and a screen
/// that stays shut is the safer of the two failures.
///
/// The blank goes up at once, even with a healthy locker: the signal reaches the compositor
/// directly, while the locker still has to turn it into an ext-session-lock request, so the
/// compositor is nearly always first and the locker takes over a moment later. Waiting for the
/// locker instead would leave the desktop visible and live after the lock was asked for. What
/// waits is the warning: it is logged only if the blank is still the compositor's own after
/// `LOCK_CLIENT_GRACE`.
pub async fn session_lock_task(
    conn: zbus::Connection,
    evlh: LoopHandle<'static, State>,
) -> Result<()> {
    let manager = ManagerProxy::new(&conn).await?;
    let path = manager
        .get_session_by_PID(std::process::id())
        .await
        .context("Failed to find our own logind session")?;
    let session = SessionProxy::builder(&conn)
        .path(path)
        .build()
        .await
        .context("Failed to build a logind session proxy")?;

    let lock = session
        .receive_lock()
        .await
        .context("Failed to subscribe to the logind Lock signal")?;
    evlh.insert_source(StreamSource::new(lock).unwrap(), |_, _, state| {
        let mut shell = state.common.shell.write();
        // A lock client got there first - it owns the screen, and it can put a password
        // prompt on it. Nothing to do.
        if shell.session_lock.is_some() {
            return;
        }
        tracing::info!(
            "logind asked to lock the session - blanking the outputs until a lock client takes \
             over"
        );
        if let Err(err) = state.common.event_loop_handle.insert_source(
            Timer::from_duration(LOCK_CLIENT_GRACE),
            |_, _, state| {
                if is_own_blank(state.common.shell.read().session_lock.as_ref()) {
                    tracing::warn!(
                        "logind asked to lock the session and no lock client answered - the \
                         outputs stay blank. There is no password prompt on a blank lock: use \
                         `loginctl unlock-session` from a VT. Check that wmde-greeter is \
                         installed and running."
                    );
                }
                TimeoutAction::Drop
            },
        ) {
            tracing::warn!(?err, "Failed to arm the lock client check");
        }
        shell.session_lock = Some(SessionLock {
            ext_session_lock: None,
            surfaces: HashMap::new(),
        });
        for output in shell.outputs() {
            state.backend.schedule_render(output);
        }
        // The blank lock hides the windows but not the seats: a grab set before it would keep
        // acting on input from behind the blank screen. Same treatment as the real lock.
        std::mem::drop(shell);
        cancel_grabs(state);
    })
    .map_err(|InsertError { error, .. }| error)
    .context("Failed to add the logind Lock signal to the event loop")?;

    let unlock = session
        .receive_unlock()
        .await
        .context("Failed to subscribe to the logind Unlock signal")?;
    evlh.insert_source(StreamSource::new(unlock).unwrap(), |_, _, state| {
        let mut shell = state.common.shell.write();
        // Only ever release our OWN blank. A client's lock is the client's to unlock, after
        // it has authenticated somebody - releasing that here would turn `loginctl
        // unlock-session` into a way past the password prompt.
        if !is_own_blank(shell.session_lock.as_ref()) {
            return;
        }
        tracing::info!("logind asked to unlock the session - releasing the blank screen");
        shell.session_lock = None;
        for output in shell.outputs() {
            state.backend.schedule_render(output);
        }
    })
    .map_err(|InsertError { error, .. }| error)
    .context("Failed to add the logind Unlock signal to the event loop")?;

    Ok(())
}
