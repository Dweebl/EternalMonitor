//! Native Windows multi-touch injection via `CreateSyntheticPointerDevice(PT_TOUCH, 10, ...)`
//! and `InjectSyntheticPointerInput`.

use std::collections::HashMap;

use eternal_wire::v2::control::{TouchContact, TouchFrame, TouchPhase, MAX_TOUCH_CONTACTS};

use super::CaptureGeometry;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ActiveContact {
    contact_id: u32,
    x_px: i32,
    y_px: i32,
    radius_x: i32,
    radius_y: i32,
}

/// Maps normalized `[0.0, 1.0]` coordinates to pixel coordinates within `rc_monitor`.
pub fn map_norm_to_monitor(x_norm: f32, y_norm: f32, rc_monitor: CaptureGeometry) -> (i32, i32) {
    let nx = if x_norm.is_finite() {
        x_norm.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let ny = if y_norm.is_finite() {
        y_norm.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let w = rc_monitor.width.max(1) as f32;
    let h = rc_monitor.height.max(1) as f32;
    let px = rc_monitor.left + (nx * (w - 1.0)).round() as i32;
    let py = rc_monitor.top + (ny * (h - 1.0)).round() as i32;
    (px, py)
}

#[cfg(windows)]
mod win32 {
    use windows::Win32::Foundation::{POINT, RECT};
    use windows::Win32::UI::Controls::{
        CreateSyntheticPointerDevice, DestroySyntheticPointerDevice, HSYNTHETICPOINTERDEVICE,
        InjectSyntheticPointerInput, POINTER_FEEDBACK_DEFAULT, POINTER_TYPE_INFO,
        POINTER_TYPE_INFO_0,
    };
    use windows::Win32::UI::Input::Pointer::{
        POINTER_FLAG_CANCELED, POINTER_FLAG_DOWN, POINTER_FLAG_INCONTACT, POINTER_FLAG_INRANGE,
        POINTER_FLAG_UP, POINTER_FLAG_UPDATE, POINTER_INFO, POINTER_TOUCH_INFO,
    };
    use windows::Win32::UI::WindowsAndMessaging::PT_TOUCH;

    pub struct TouchDeviceHandle {
        pub handle: HSYNTHETICPOINTERDEVICE,
    }

    // SAFETY: HSYNTHETICPOINTERDEVICE is an opaque kernel handle owned exclusively
    // by `NativeTouchInjector` on the input thread.
    unsafe impl Send for TouchDeviceHandle {}

    impl TouchDeviceHandle {
        pub fn create(max_contacts: u32) -> Result<Self, windows::core::Error> {
            let handle = unsafe {
                CreateSyntheticPointerDevice(PT_TOUCH, max_contacts, POINTER_FEEDBACK_DEFAULT)?
            };
            Ok(Self { handle })
        }

        pub fn inject(&self, infos: &[POINTER_TYPE_INFO]) -> Result<(), windows::core::Error> {
            if infos.is_empty() {
                return Ok(());
            }
            unsafe { InjectSyntheticPointerInput(self.handle, infos) }
        }
    }

    impl Drop for TouchDeviceHandle {
        fn drop(&mut self) {
            unsafe {
                DestroySyntheticPointerDevice(self.handle);
            }
        }
    }

    pub fn make_touch_info(
        pointer_id: u32,
        x: i32,
        y: i32,
        rx: i32,
        ry: i32,
        flags: windows::Win32::UI::Input::Pointer::POINTER_FLAGS,
    ) -> POINTER_TYPE_INFO {
        let rx = rx.max(1);
        let ry = ry.max(1);
        POINTER_TYPE_INFO {
            r#type: PT_TOUCH,
            Anonymous: POINTER_TYPE_INFO_0 {
                touchInfo: POINTER_TOUCH_INFO {
                    pointerInfo: POINTER_INFO {
                        pointerType: PT_TOUCH,
                        pointerId: pointer_id,
                        frameId: 0,
                        pointerFlags: flags,
                        sourceDevice: Default::default(),
                        hwndTarget: Default::default(),
                        ptPixelLocation: POINT { x, y },
                        ptHimetricLocation: POINT::default(),
                        ptPixelLocationRaw: POINT { x, y },
                        ptHimetricLocationRaw: POINT::default(),
                        dwTime: 0,
                        historyCount: 1,
                        InputData: 0,
                        dwKeyStates: 0,
                        PerformanceCount: 0,
                        ButtonChangeType: Default::default(),
                    },
                    touchFlags: 0,
                    touchMask: 0x0001 | 0x0002, // TOUCH_MASK_CONTACTAREA | TOUCH_MASK_ORIENTATION
                    rcContact: RECT {
                        left: x - rx,
                        top: y - ry,
                        right: x + rx,
                        bottom: y + ry,
                    },
                    rcContactRaw: RECT {
                        left: x - rx,
                        top: y - ry,
                        right: x + rx,
                        bottom: y + ry,
                    },
                    orientation: 0,
                    pressure: 0,
                },
            },
        }
    }

    pub fn phase_flags(
        phase: super::TouchPhase,
    ) -> windows::Win32::UI::Input::Pointer::POINTER_FLAGS {
        match phase {
            super::TouchPhase::Down => {
                POINTER_FLAG_DOWN | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT
            }
            super::TouchPhase::Move => {
                POINTER_FLAG_UPDATE | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT
            }
            super::TouchPhase::Up => POINTER_FLAG_UP,
            super::TouchPhase::Cancel => POINTER_FLAG_UP | POINTER_FLAG_CANCELED,
        }
    }
}

/// Stateful multi-touch injector that maintains active contact state across frames
/// and injects up to 10 simultaneous contacts into Windows.
pub struct NativeTouchInjector {
    active: HashMap<u32, ActiveContact>,
    #[cfg(windows)]
    device: Option<win32::TouchDeviceHandle>,
}

impl Default for NativeTouchInjector {
    fn default() -> Self {
        Self::new()
    }
}

impl NativeTouchInjector {
    pub fn new() -> Self {
        Self {
            active: HashMap::with_capacity(MAX_TOUCH_CONTACTS),
            #[cfg(windows)]
            device: None,
        }
    }

    pub fn active_count(&self) -> usize {
        self.active.len()
    }

    /// Processes one `TouchFrame` against `rc_monitor`, updating active contact state
    /// and injecting into Windows when running on Windows.
    pub fn inject_frame(&mut self, frame: &TouchFrame, rc_monitor: CaptureGeometry) {
        #[cfg(windows)]
        if self.device.is_none() {
            match win32::TouchDeviceHandle::create(MAX_TOUCH_CONTACTS as u32) {
                Ok(dev) => self.device = Some(dev),
                Err(err) => {
                    tracing::warn!(?err, "CreateSyntheticPointerDevice(PT_TOUCH) failed");
                    return;
                }
            }
        }

        #[cfg(windows)]
        let mut batch = Vec::with_capacity(frame.contacts.len().min(MAX_TOUCH_CONTACTS));

        for c in frame.contacts.iter().take(MAX_TOUCH_CONTACTS) {
            let (px, py) = map_norm_to_monitor(c.x, c.y, rc_monitor);
            let rx = if c.radius_x.is_finite() {
                c.radius_x.round() as i32
            } else {
                4
            };
            let ry = if c.radius_y.is_finite() {
                c.radius_y.round() as i32
            } else {
                4
            };

            match c.phase {
                TouchPhase::Down | TouchPhase::Move => {
                    self.active.insert(
                        c.contact_id,
                        ActiveContact {
                            contact_id: c.contact_id,
                            x_px: px,
                            y_px: py,
                            radius_x: rx,
                            radius_y: ry,
                        },
                    );
                }
                TouchPhase::Up | TouchPhase::Cancel => {
                    self.active.remove(&c.contact_id);
                }
            }

            #[cfg(windows)]
            {
                let flags = win32::phase_flags(c.phase);
                batch.push(win32::make_touch_info(c.contact_id, px, py, rx, ry, flags));
            }
        }

        #[cfg(windows)]
        if let Some(dev) = &self.device {
            if let Err(err) = dev.inject(&batch) {
                tracing::warn!(?err, "InjectSyntheticPointerInput(PT_TOUCH) failed");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_normalized_coordinates_to_monitor_rect() {
        let mon = CaptureGeometry {
            left: 1920,
            top: 0,
            width: 2560,
            height: 1440,
        };
        assert_eq!(map_norm_to_monitor(0.0, 0.0, mon), (1920, 0));
        assert_eq!(map_norm_to_monitor(1.0, 1.0, mon), (1920 + 2559, 1439));
        assert_eq!(map_norm_to_monitor(-0.5, 2.0, mon), (1920, 1439));
    }

    #[test]
    fn maintains_active_contact_state_across_frames() {
        let mon = CaptureGeometry {
            left: 0,
            top: 0,
            width: 1920,
            height: 1080,
        };
        let mut inj = NativeTouchInjector::new();
        assert_eq!(inj.active_count(), 0);

        inj.inject_frame(
            &TouchFrame {
                timestamp_us: 100,
                contacts: vec![
                    TouchContact {
                        contact_id: 1,
                        phase: TouchPhase::Down,
                        x: 0.2,
                        y: 0.3,
                        radius_x: 5.0,
                        radius_y: 5.0,
                    },
                    TouchContact {
                        contact_id: 2,
                        phase: TouchPhase::Down,
                        x: 0.7,
                        y: 0.8,
                        radius_x: 5.0,
                        radius_y: 5.0,
                    },
                ],
            },
            mon,
        );
        assert_eq!(inj.active_count(), 2);

        inj.inject_frame(
            &TouchFrame {
                timestamp_us: 200,
                contacts: vec![TouchContact {
                    contact_id: 1,
                    phase: TouchPhase::Up,
                    x: 0.2,
                    y: 0.3,
                    radius_x: 5.0,
                    radius_y: 5.0,
                }],
            },
            mon,
        );
        assert_eq!(inj.active_count(), 1);

        inj.inject_frame(
            &TouchFrame {
                timestamp_us: 300,
                contacts: vec![TouchContact {
                    contact_id: 2,
                    phase: TouchPhase::Cancel,
                    x: 0.7,
                    y: 0.8,
                    radius_x: 5.0,
                    radius_y: 5.0,
                }],
            },
            mon,
        );
        assert_eq!(inj.active_count(), 0);
    }
}
