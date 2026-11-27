//! Native overlay geometry in OpenVR tracking coordinates.

use super::{overlay_render::RgbaFrame, OverlayTransform, TrackingOrigin};
use crate::config::{Config, OverlayAnchor};

/// Parameters for OpenVR's transform, width and alpha calls.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OverlayPlacement {
    pub transform: OverlayTransform,
    pub width_m: f32,
    pub opacity: f32,
}

impl OverlayPlacement {
    /// Derive the display height in meters from the width and the texture aspect ratio.
    pub fn height_m(&self, frame: &RgbaFrame) -> f32 {
        self.width_m * (frame.height() as f32 / frame.width() as f32)
    }
}

/// Build the placement from settings and the current controller role indices.
///
/// Indices are supplied by the caller. A missing controller is represented by
/// `None`. Offsets and distance are in meters, and rotation is in degrees
/// about the anchor's positive Z axis. Backend selection is handled by the caller.
///
/// # Errors
///
/// Returns a validation error for invalid placement settings.
/// Returns `Ok(None)` when the selected controller is unavailable.
pub fn overlay_placement(
    config: &Config,
    left_device_index: Option<u32>,
    right_device_index: Option<u32>,
) -> Result<Option<OverlayPlacement>, &'static str> {
    config.validate_overlay_placement()?;
    let (sin, cos) = config.overlay_rotation_deg.to_radians().sin_cos();
    let (sin, cos) = (sin as f32, cos as f32);
    let matrix = [
        [cos, -sin, 0.0, config.overlay_x as f32],
        [sin, cos, 0.0, config.overlay_y as f32],
        [
            0.0,
            0.0,
            1.0,
            (config.overlay_z - config.overlay_distance_m) as f32,
        ],
    ];
    let relative = |device_index| OverlayTransform::TrackedDeviceRelative {
        device_index,
        matrix,
    };
    let transform = match config.overlay_anchor {
        OverlayAnchor::Hmd => Some(relative(0)),
        OverlayAnchor::Left => left_device_index.map(relative),
        OverlayAnchor::Right => right_device_index.map(relative),
        OverlayAnchor::World => Some(OverlayTransform::Absolute {
            origin: TrackingOrigin::Standing,
            matrix,
        }),
    };
    Ok(transform.map(|transform| OverlayPlacement {
        transform,
        width_m: (config.overlay_width_m * config.overlay_scale) as f32,
        opacity: config.overlay_opacity as f32,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_placement_preserves_texture_aspect_ratio() {
        let config = Config::default();
        let placement = overlay_placement(&config, None, None).unwrap().unwrap();
        let frame = RgbaFrame::test_frame(0);
        assert!((placement.width_m - 0.6).abs() < 1e-6);
        assert!(
            (placement.height_m(&frame) - 0.6 * frame.height() as f32 / frame.width() as f32).abs()
                < 1e-6
        );
        assert!(config.validate_overlay_placement().is_ok());
    }

    fn assert_matrix(actual: [[f32; 4]; 3], expected: [[f32; 4]; 3]) {
        for (actual, expected) in actual
            .into_iter()
            .flatten()
            .zip(expected.into_iter().flatten())
        {
            assert!((actual - expected).abs() < 1e-6, "{actual} != {expected}");
        }
    }

    #[test]
    fn anchors_select_openvr_space_and_rotate_in_place() {
        let mut config = Config {
            overlay_x: 0.25,
            overlay_y: 0.5,
            overlay_z: -0.25,
            overlay_distance_m: 1.5,
            overlay_rotation_deg: 90.0,
            overlay_width_m: 0.5,
            overlay_scale: 1.5,
            overlay_opacity: 0.75,
            ..Config::default()
        };
        let expected = [
            [0.0, -1.0, 0.0, 0.25],
            [1.0, 0.0, 0.0, 0.5],
            [0.0, 0.0, 1.0, -1.75],
        ];
        for (anchor, expected_index) in [
            (OverlayAnchor::Hmd, Some(0)),
            (OverlayAnchor::Left, Some(7)),
            (OverlayAnchor::Right, Some(4)),
            (OverlayAnchor::World, None),
        ] {
            config.overlay_anchor = anchor;
            let placement = overlay_placement(&config, Some(7), Some(4))
                .unwrap()
                .unwrap();
            match (placement.transform, expected_index) {
                (
                    OverlayTransform::TrackedDeviceRelative {
                        device_index,
                        matrix,
                    },
                    Some(index),
                ) => {
                    assert_eq!(device_index, index);
                    assert_matrix(matrix, expected);
                }
                (
                    OverlayTransform::Absolute {
                        origin: TrackingOrigin::Standing,
                        matrix,
                    },
                    None,
                ) => {
                    assert_matrix(matrix, expected);
                }
                _ => panic!("unexpected OpenVR tracking space for {anchor:?}"),
            }
            assert_eq!(placement.width_m, 0.75);
            assert_eq!(placement.opacity, 0.75);
            let frame = RgbaFrame::test_frame(0);
            assert!((placement.height_m(&frame) - 0.078125).abs() < 1e-6);
        }
    }

    #[test]
    fn unavailable_controller_and_invalid_input_are_distinct() {
        let mut config = Config {
            overlay_anchor: OverlayAnchor::Left,
            ..Config::default()
        };
        assert!(overlay_placement(&config, None, Some(4)).unwrap().is_none());
        config.overlay_anchor = OverlayAnchor::Right;
        assert!(overlay_placement(&config, Some(7), None).unwrap().is_none());
        config.overlay_x = f64::INFINITY;
        assert!(overlay_placement(&config, Some(7), Some(4)).is_err());
    }

    #[test]
    fn default_transform_is_one_meter_in_front_of_hmd() {
        let placement = overlay_placement(&Config::default(), None, None)
            .unwrap()
            .unwrap();
        let OverlayTransform::TrackedDeviceRelative {
            device_index: 0,
            matrix,
        } = placement.transform
        else {
            panic!("expected HMD-relative placement");
        };
        assert_matrix(
            matrix,
            [
                [1.0, 0.0, 0.0, 0.0],
                [0.0, 1.0, 0.0, 0.0],
                [0.0, 0.0, 1.0, -1.0],
            ],
        );
    }
}
