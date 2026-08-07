//! Screensaver / idle inhibitor for the Linux (libei) receiver.
//!
//! While lan-mouse drives the desktop remotely, the desktop sees no *local*
//! input, so GNOME idles → blanks → locks. On lock, GNOME tears down the
//! libei/RemoteDesktop stream and refuses to recreate it while locked — the
//! documented "black hole" where cursor/keystrokes stream into a no-op until a
//! manual restart. To prevent that we hold an `org.freedesktop.ScreenSaver`
//! inhibitor for as long as emulation is up.
//!
//! This talks to gnome-shell directly on the **session bus** — deliberately NOT
//! the `org.freedesktop.portal.Inhibit` portal, which rides `xdg-desktop-portal`
//! (that connection has crashed and wedged input before; see the clipboard
//! incident). gnome-shell also drops the inhibitor automatically if our bus
//! connection closes, so an unclean exit still releases it.

#[cfg(all(unix, not(target_os = "macos"), feature = "libei_emulation"))]
mod imp {
    use ashpd::zbus::Connection;

    const DEST: &str = "org.freedesktop.ScreenSaver";
    const PATH: &str = "/org/freedesktop/ScreenSaver";
    const IFACE: &str = "org.freedesktop.ScreenSaver";

    /// Holds an active screensaver inhibition; release it with [`release`].
    pub struct ScreenSaverInhibitor {
        connection: Connection,
        cookie: u32,
    }

    impl ScreenSaverInhibitor {
        /// Acquire a screensaver/idle inhibition. Returns `None` (and logs) on
        /// any error so a missing/broken screensaver service never blocks or
        /// crashes emulation.
        pub async fn acquire() -> Option<Self> {
            match Self::try_acquire().await {
                Ok(inhibitor) => {
                    log::info!("screensaver/idle inhibited (remote input session active)");
                    Some(inhibitor)
                }
                Err(e) => {
                    log::warn!("could not inhibit screensaver/idle: {e}");
                    None
                }
            }
        }

        async fn try_acquire() -> Result<Self, ashpd::zbus::Error> {
            let connection = Connection::session().await?;
            let reply = connection
                .call_method(
                    Some(DEST),
                    PATH,
                    Some(IFACE),
                    "Inhibit",
                    &("de.feschber.LanMouse", "remote input session active"),
                )
                .await?;
            let cookie: u32 = reply.body().deserialize()?;
            Ok(Self { connection, cookie })
        }

        /// Release the inhibition. gnome-shell also drops it on connection
        /// close, so this is best-effort on a clean shutdown.
        pub async fn release(self) {
            match self
                .connection
                .call_method(Some(DEST), PATH, Some(IFACE), "UnInhibit", &(self.cookie,))
                .await
            {
                Ok(_) => log::info!("screensaver/idle inhibitor released"),
                Err(e) => log::warn!("failed to release screensaver inhibitor: {e}"),
            }
        }
    }
}

#[cfg(not(all(unix, not(target_os = "macos"), feature = "libei_emulation")))]
mod imp {
    /// No-op inhibitor for builds without a Linux libei receiver (e.g. the
    /// macOS sender), so `service.rs` compiles unconditionally.
    pub struct ScreenSaverInhibitor;

    impl ScreenSaverInhibitor {
        pub async fn acquire() -> Option<Self> {
            None
        }

        pub async fn release(self) {}
    }
}

pub(crate) use imp::ScreenSaverInhibitor;
