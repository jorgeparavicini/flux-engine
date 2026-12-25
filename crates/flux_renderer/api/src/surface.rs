use raw_window_handle::{RawDisplayHandle, RawWindowHandle};
use std::ops::Deref;

/// Window-system integration the renderer draws to, supplied by the
/// application before the render backend is initialized.
pub trait SurfaceProvider {
    fn display_handle(&self) -> RawDisplayHandle;

    fn window_handle(&self) -> RawWindowHandle;

    fn extent(&self) -> (u32, u32);

    fn request_redraw(&self);
}

/// The window the renderer presents to. The application constructs it around
/// its own [`SurfaceProvider`] and passes it to the renderer's schedules
/// among their non-send resources, because windows belong to a thread.
pub struct PresentTarget {
    pub provider: Box<dyn SurfaceProvider>,
}

impl Deref for PresentTarget {
    type Target = Box<dyn SurfaceProvider>;

    fn deref(&self) -> &Self::Target {
        &self.provider
    }
}
