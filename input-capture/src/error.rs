use thiserror::Error;

#[derive(Debug, Error)]
pub enum InputCaptureError {
    #[error("error creating input-capture: `{0}`")]
    Create(#[from] CaptureCreationError),
    #[error("error while capturing input: `{0}`")]
    Capture(#[from] CaptureError),
}

impl InputCaptureError {
    /// the user intentionally denied (or dismissed) the permission request
    pub fn cancelled_by_user(&self) -> bool {
        match self {
            InputCaptureError::Create(e) => e.cancelled_by_user(),
            InputCaptureError::Capture(e) => e.cancelled_by_user(),
        }
    }
}

#[cfg(libei)]
use ashpd::desktop::ResponseError;
#[cfg(target_os = "macos")]
use core_graphics::base::CGError;

#[derive(Debug, Error)]
pub enum CaptureError {
    #[error("activation stream closed unexpectedly")]
    ActivationClosed,
    #[error("capture stream was closed")]
    EndOfStream,
    #[error("io error: `{0}`")]
    Io(#[from] std::io::Error),
    #[cfg(libei)]
    #[error("libei error: `{0}`")]
    Reis(#[from] reis::Error),
    #[cfg(libei)]
    #[error(transparent)]
    Portal(#[from] ashpd::Error),
    #[cfg(libei)]
    #[error("libei disconnected - reason: `{0}`")]
    Disconnected(String),
    #[cfg(target_os = "macos")]
    #[error("failed to warp mouse cursor: `{0}`")]
    WarpCursor(CGError),
    #[cfg(target_os = "macos")]
    #[error("reset_mouse_position called without a connected client")]
    ResetMouseWithoutClient,
    #[cfg(target_os = "macos")]
    #[error("core-graphics error: {0}")]
    CoreGraphics(CGError),
    #[cfg(target_os = "macos")]
    #[error("unable to map key event: {0}")]
    KeyMapError(i64),
    #[cfg(target_os = "macos")]
    #[error("Event tap disabled")]
    EventTapDisabled,
}

impl CaptureError {
    /// request was intentionally denied by the user
    ///
    /// GNOME shows the InputCapture permission dialog when the *session* is
    /// started, so a dismissed dialog surfaces here rather than in
    /// [`CaptureCreationError`].
    #[cfg(libei)]
    pub fn cancelled_by_user(&self) -> bool {
        matches!(
            self,
            CaptureError::Portal(ashpd::Error::Response(ResponseError::Cancelled))
        )
    }
    #[cfg(not(libei))]
    pub fn cancelled_by_user(&self) -> bool {
        false
    }
}

#[derive(Debug, Error)]
pub enum CaptureCreationError {
    #[error("no backend available")]
    NoAvailableBackend,
    #[cfg(libei)]
    #[error("error creating input-capture-portal backend: `{0}`")]
    Libei(#[from] LibeiCaptureCreationError),
    #[cfg(target_os = "macos")]
    #[error("error creating macos capture backend: `{0}`")]
    MacOS(#[from] MacosCaptureCreationError),
}

impl CaptureCreationError {
    /// request was intentionally denied by the user
    #[cfg(libei)]
    pub fn cancelled_by_user(&self) -> bool {
        matches!(
            self,
            CaptureCreationError::Libei(LibeiCaptureCreationError::Ashpd(ashpd::Error::Response(
                ResponseError::Cancelled
            )))
        )
    }
    #[cfg(not(libei))]
    pub fn cancelled_by_user(&self) -> bool {
        false
    }
}

#[cfg(libei)]
#[derive(Debug, Error)]
pub enum LibeiCaptureCreationError {
    #[error("xdg-desktop-portal: `{0}`")]
    Ashpd(#[from] ashpd::Error),
}

#[cfg(target_os = "macos")]
#[derive(Debug, Error)]
pub enum MacosCaptureCreationError {
    #[error("event source creation failed!")]
    EventSourceCreation,
    #[error("event tap creation failed")]
    EventTapCreation,
    #[error("accessibility permission is required")]
    AccessibilityPermission,
    #[error("input monitoring permission is required")]
    InputMonitoringPermission,
    #[error("failed to set CG Cursor property")]
    CGCursorProperty,
    #[error("failed to get display ids: {0}")]
    ActiveDisplays(CGError),
}
