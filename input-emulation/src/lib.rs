use async_trait::async_trait;
use std::{
    collections::{HashMap, HashSet},
    fmt::Display,
    sync::{Arc, Mutex},
};

use input_event::{Event, KeyboardEvent};

pub use self::error::{EmulationCreationError, EmulationError, InputEmulationError};

#[cfg(libei)]
mod libei;

#[cfg(target_os = "macos")]
mod macos;

/// fallback input emulation (logs events)
mod dummy;
mod error;
/// pure, platform-agnostic key/scroll remaps applied by the libei backend
mod remap;

pub type EmulationHandle = u64;

/// This device's virtual-desktop size in px, shared with whoever resolves it.
///
/// Shared rather than passed by value because it changes under a running
/// backend: a monitor that was asleep when the daemon started shows up later,
/// and re-creating emulation to pick that up would mean another portal dialog.
/// Unset means the size isn't known and the backend shouldn't warp.
#[derive(Clone, Default)]
pub struct ScreenSize(Arc<Mutex<Option<(u32, u32)>>>);

impl ScreenSize {
    pub fn get(&self) -> Option<(u32, u32)> {
        *self.0.lock().expect("screen size lock")
    }

    pub fn set(&self, size: Option<(u32, u32)>) {
        *self.0.lock().expect("screen size lock") = size;
    }
}

/// The ordered list of backends to try when the config does not pin one
/// (`emulation_backend` unset → auto).
///
/// `Dummy` is deliberately excluded whenever a real backend is compiled in. It
/// accepts every event, does nothing, and reports "enabled" — so a *transient*
/// real-backend failure (e.g. GNOME tears down the libei/RemoteDesktop stream
/// when the screensaver/lock kicks in, then rejects re-creation while the
/// session is locked) would silently degrade to a no-op receiver. The sender's
/// health check (Pong `emulation_active`) then reads "enabled" and keeps
/// streaming the cursor + keystrokes into a black hole, staying stuck on
/// `dummy` until a manual restart. Excluding it makes auto-select report
/// emulation as *disabled* instead, so the sender releases capture and the
/// retry loop re-tries the real backend until the session is usable again.
/// `Dummy` is only auto-selected when it is the sole backend available
/// (headless / test builds with no real emulation compiled in).
fn auto_backends() -> Vec<Backend> {
    vec![
        #[cfg(libei)]
        Backend::Libei,
        #[cfg(target_os = "macos")]
        Backend::MacOs,
        #[cfg(all(not(libei), not(target_os = "macos")))]
        Backend::Dummy,
    ]
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Backend {
    #[cfg(libei)]
    Libei,
    #[cfg(target_os = "macos")]
    MacOs,
    Dummy,
}

impl Display for Backend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            #[cfg(libei)]
            Backend::Libei => write!(f, "libei"),
            #[cfg(target_os = "macos")]
            Backend::MacOs => write!(f, "macos"),
            Backend::Dummy => write!(f, "dummy"),
        }
    }
}

pub struct InputEmulation {
    emulation: Box<dyn Emulation>,
    handles: HashSet<EmulationHandle>,
    pressed_keys: HashMap<EmulationHandle, HashSet<u32>>,
}

impl InputEmulation {
    async fn with_backend(
        backend: Backend,
        screen: ScreenSize,
    ) -> Result<InputEmulation, EmulationCreationError> {
        let emulation: Box<dyn Emulation> = match backend {
            #[cfg(libei)]
            Backend::Libei => Box::new(libei::LibeiEmulation::new(screen.clone()).await?),
            #[cfg(target_os = "macos")]
            Backend::MacOs => Box::new(macos::MacOSEmulation::new()?),
            Backend::Dummy => Box::new(dummy::DummyEmulation::new()),
        };
        let _ = screen;
        Ok(Self {
            emulation,
            handles: HashSet::new(),
            pressed_keys: HashMap::new(),
        })
    }

    /// `screen` is this receiver's virtual-desktop size, used by the libei
    /// backend to place the cursor at the crossing point on enter (see
    /// [`InputEmulation::enter`]). Unset disables that warp.
    pub async fn new(
        backend: Option<Backend>,
        screen: ScreenSize,
    ) -> Result<InputEmulation, EmulationCreationError> {
        if let Some(backend) = backend {
            let b = Self::with_backend(backend, screen).await;
            if b.is_ok() {
                log::info!("using emulation backend: {backend}");
            }
            return b;
        }

        for backend in auto_backends() {
            match Self::with_backend(backend, screen.clone()).await {
                Ok(b) => {
                    log::info!("using emulation backend: {backend}");
                    return Ok(b);
                }
                Err(e) if e.cancelled_by_user() => return Err(e),
                Err(e) => log::warn!("{e}"),
            }
        }

        Err(EmulationCreationError::NoAvailableBackend)
    }

    pub async fn consume(
        &mut self,
        event: Event,
        handle: EmulationHandle,
    ) -> Result<(), EmulationError> {
        match event {
            Event::Keyboard(KeyboardEvent::Key { key, state, .. }) => {
                // prevent double pressed / released keys
                if self.update_pressed_keys(handle, key, state) {
                    self.emulation.consume(event, handle).await?;
                }
                Ok(())
            }
            _ => self.emulation.consume(event, handle).await,
        }
    }

    /// Place the cursor at the crossing point on entry. `x_frac`/`y_frac` are
    /// normalized screen coordinates (0.0–1.0). Backends that can't position
    /// absolutely (or lack a screen size) treat this as a no-op.
    pub async fn enter(&mut self, handle: EmulationHandle, x_frac: f32, y_frac: f32) {
        self.emulation.enter(handle, x_frac, y_frac).await
    }

    pub async fn create(&mut self, handle: EmulationHandle) -> bool {
        if self.handles.insert(handle) {
            self.pressed_keys.insert(handle, HashSet::new());
            self.emulation.create(handle).await;
            true
        } else {
            false
        }
    }

    pub async fn destroy(&mut self, handle: EmulationHandle) {
        let _ = self.release_keys(handle).await;
        if self.handles.remove(&handle) {
            self.pressed_keys.remove(&handle);
            self.emulation.destroy(handle).await
        }
    }

    pub async fn terminate(&mut self) {
        for handle in self.handles.iter().cloned().collect::<Vec<_>>() {
            self.destroy(handle).await
        }
        self.emulation.terminate().await
    }

    pub async fn release_keys(&mut self, handle: EmulationHandle) -> Result<(), EmulationError> {
        if let Some(keys) = self.pressed_keys.get_mut(&handle) {
            let keys = keys.drain().collect::<Vec<_>>();
            for key in keys {
                let event = Event::Keyboard(KeyboardEvent::Key {
                    time: 0,
                    key,
                    state: 0,
                });
                self.emulation.consume(event, handle).await?;
                if let Ok(key) = input_event::scancode::Linux::try_from(key) {
                    log::warn!("releasing stuck key: {key:?}");
                }
            }
        }

        let event = Event::Keyboard(KeyboardEvent::Modifiers {
            depressed: 0,
            latched: 0,
            locked: 0,
            group: 0,
        });
        self.emulation.consume(event, handle).await?;
        Ok(())
    }

    pub fn has_pressed_keys(&self, handle: EmulationHandle) -> bool {
        self.pressed_keys
            .get(&handle)
            .is_some_and(|p| !p.is_empty())
    }

    /// update the pressed_keys for the given handle
    /// returns whether the event should be processed
    fn update_pressed_keys(&mut self, handle: EmulationHandle, key: u32, state: u8) -> bool {
        let Some(pressed_keys) = self.pressed_keys.get_mut(&handle) else {
            return false;
        };

        if state == 0 {
            // currently pressed => can release
            pressed_keys.remove(&key)
        } else {
            // currently not pressed => can press
            pressed_keys.insert(key)
        }
    }
}

#[async_trait]
trait Emulation: Send {
    async fn consume(
        &mut self,
        event: Event,
        handle: EmulationHandle,
    ) -> Result<(), EmulationError>;
    async fn create(&mut self, handle: EmulationHandle);
    async fn destroy(&mut self, handle: EmulationHandle);
    async fn terminate(&mut self);
    /// Position the cursor at the crossing point on entry. Default no-op for
    /// backends that can't position absolutely.
    async fn enter(&mut self, _handle: EmulationHandle, _x_frac: f32, _y_frac: f32) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pressing keys should be tracked per-handle, redundant presses
    /// suppressed, and `release_keys` should drain them — the logic that
    /// prevents phantom-held keys on the receiver. Uses the always-present
    /// `Dummy` backend so no real hardware/permissions are involved.
    #[tokio::test]
    async fn dummy_backend_tracks_and_releases_stuck_keys() {
        let mut emu = InputEmulation::new(Some(Backend::Dummy), ScreenSize::default())
            .await
            .expect("dummy backend");
        let handle: EmulationHandle = 1;
        assert!(emu.create(handle).await);
        assert!(!emu.has_pressed_keys(handle));

        // press two distinct keys
        for key in [30u32, 42u32] {
            emu.consume(
                Event::Keyboard(KeyboardEvent::Key {
                    time: 0,
                    key,
                    state: 1,
                }),
                handle,
            )
            .await
            .expect("consume");
        }
        assert!(emu.has_pressed_keys(handle), "keys should be tracked");

        // a redundant second press of an already-pressed key is suppressed
        // (update_pressed_keys returns false); still exactly the same set held
        assert!(!emu.update_pressed_keys(handle, 30, 1));

        // releasing drains every tracked key
        emu.release_keys(handle).await.expect("release");
        assert!(
            !emu.has_pressed_keys(handle),
            "no keys should remain pressed after release_keys"
        );
    }

    /// Auto-select (config `emulation_backend` unset) must NEVER silently fall
    /// back to the no-op `Dummy` backend when a real backend is compiled in.
    /// Regression test for the screensaver black-hole: GNOME tore down libei on
    /// lock, auto-recreate fell back to `dummy`, and the Mac streamed input into
    /// a receiver that ate it while reporting "enabled". See [`auto_backends`].
    #[test]
    fn auto_select_never_falls_back_to_dummy_with_a_real_backend() {
        let backends = auto_backends();
        let has_real_backend = cfg!(libei) || cfg!(target_os = "macos");
        if has_real_backend {
            assert!(
                !backends.contains(&Backend::Dummy),
                "auto-select must not include the no-op Dummy backend when a \
                 real backend is available; got {backends:?}"
            );
            assert!(
                !backends.is_empty(),
                "a real backend is compiled in but auto-select list is empty"
            );
        } else {
            // headless / test build: Dummy is the only thing we can offer
            assert_eq!(backends, vec![Backend::Dummy]);
        }
    }

    /// `terminate` must release keys on all handles (destroying them), so a
    /// stuck modifier can't outlive the emulation.
    #[tokio::test]
    async fn terminate_releases_all_handles() {
        let mut emu = InputEmulation::new(Some(Backend::Dummy), ScreenSize::default())
            .await
            .expect("dummy backend");
        let handle: EmulationHandle = 7;
        emu.create(handle).await;
        emu.consume(
            Event::Keyboard(KeyboardEvent::Key {
                time: 0,
                key: 103,
                state: 1,
            }),
            handle,
        )
        .await
        .expect("consume");
        assert!(emu.has_pressed_keys(handle));

        emu.terminate().await;
        // handle is gone; an unknown handle reports no pressed keys
        assert!(!emu.has_pressed_keys(handle));
    }
}
