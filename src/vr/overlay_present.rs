//! Transfer an overlay texture through the SetOverlayRaw boundary.

use super::overlay_render::RgbaFrame;
use sha2::{Digest, Sha256};
use std::{fmt, io};

/// Texture upload for one live overlay handle.
pub trait OverlayRawTarget {
    type Error;

    /// Upload tightly packed RGBA8 pixels with a depth of four bytes per pixel.
    ///
    /// # Errors
    ///
    /// Returns the backend's error from SetOverlayRaw.
    fn set_overlay_raw(&mut self, frame: &RgbaFrame) -> Result<(), Self::Error>;
}

/// A render, texture upload, or overlay control failure.
#[derive(Debug)]
pub enum PresentError<E> {
    Render(io::Error),
    Upload(E),
    Control(E),
}

impl<E: fmt::Display> fmt::Display for PresentError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Render(error) => write!(f, "overlay render failed: {error}"),
            Self::Upload(error) => write!(f, "SetOverlayRaw failed: {error}"),
            Self::Control(error) => error.fmt(f),
        }
    }
}

impl<E: std::error::Error + 'static> std::error::Error for PresentError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Render(error) => Some(error),
            Self::Upload(error) | Self::Control(error) => Some(error),
        }
    }
}

/// Caches the last successfully uploaded texture for the lifetime of one overlay handle.
///
/// Create a new presenter when replacing the handle or clearing its texture.
pub struct OverlayPresenter<T> {
    target: T,
    last_upload: Option<[u8; 32]>,
}

impl<T: OverlayRawTarget> OverlayPresenter<T> {
    pub fn new(target: T) -> Self {
        Self {
            target,
            last_upload: None,
        }
    }

    pub(super) fn target(&self) -> &T {
        &self.target
    }

    /// Upload a changed texture and report whether a transfer occurred.
    ///
    /// The render callback runs only while the caller marks the overlay visible.
    ///
    /// # Errors
    ///
    /// Returns the rendering or upload error. Only successful uploads update the cache.
    pub fn present(
        &mut self,
        visible: bool,
        render: impl FnOnce() -> io::Result<RgbaFrame>,
    ) -> Result<bool, PresentError<T::Error>> {
        if !visible {
            return Ok(false);
        }

        let frame = render().map_err(PresentError::Render)?;
        let mut hash = Sha256::new();
        hash.update(frame.width().to_le_bytes());
        hash.update(frame.height().to_le_bytes());
        hash.update(frame.pixels());
        let hash = hash.finalize().into();
        if self.last_upload == Some(hash) {
            return Ok(false);
        }

        self.target
            .set_overlay_raw(&frame)
            .map_err(PresentError::Upload)?;
        self.last_upload = Some(hash);
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct FakeTarget {
        uploads: usize,
        fail_next: bool,
    }

    impl OverlayRawTarget for FakeTarget {
        type Error = &'static str;

        fn set_overlay_raw(&mut self, frame: &RgbaFrame) -> Result<(), Self::Error> {
            self.uploads += 1;
            assert_eq!(
                frame.pixels().len(),
                (frame.width() * frame.height() * 4) as usize
            );
            if std::mem::take(&mut self.fail_next) {
                return Err("upload failed");
            }
            Ok(())
        }
    }

    #[test]
    fn uploads_only_changed_frames() {
        let mut presenter = OverlayPresenter::new(FakeTarget::default());
        let frame = |value| Ok(RgbaFrame::test_frame(value));
        assert!(presenter.present(true, || frame(1)).unwrap());
        assert!(!presenter.present(true, || frame(1)).unwrap());
        assert!(presenter.present(true, || frame(2)).unwrap());
        assert_eq!(presenter.target.uploads, 2);
    }

    #[test]
    fn hidden_overlay_skips_render_and_transfer() {
        let mut presenter = OverlayPresenter::new(FakeTarget::default());
        assert!(!presenter
            .present(false, || panic!("rendered while hidden"))
            .unwrap());
        assert_eq!(presenter.target.uploads, 0);
    }

    #[test]
    fn forwards_errors_and_retries_failed_uploads() {
        let mut presenter = OverlayPresenter::new(FakeTarget {
            fail_next: true,
            ..FakeTarget::default()
        });
        let frame = || Ok(RgbaFrame::test_frame(1));
        assert!(matches!(
            presenter.present(true, || Err(io::ErrorKind::NotFound.into())),
            Err(PresentError::Render(error)) if error.kind() == io::ErrorKind::NotFound
        ));
        assert_eq!(presenter.target.uploads, 0);
        assert!(matches!(
            presenter.present(true, frame),
            Err(PresentError::Upload("upload failed"))
        ));
        assert!(presenter.present(true, frame).unwrap());
        assert!(!presenter.present(true, frame).unwrap());
        assert_eq!(presenter.target.uploads, 2);
    }
}
