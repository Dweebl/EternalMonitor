//! Native Windows multi-touch injection via `CreateSyntheticPointerDevice(PT_TOUCH, 10, ...)`
//! and `InjectSyntheticPointerInput`.
//!
//! Portable state machine (`TouchDevice<A>`) handles:
//! - Virtual-screen-relative coordinate mapping (`desktop_pixel_to_pointer_location`)
//! - Stable slot IDs in `0..MAX_TOUCH_CONTACTS` recycled on release/cancel
//! - Complete active-contact snapshots on every `InjectSyntheticPointerInput` call
//! - Exact previous `last_px` coordinates on `POINTER_FLAG_UP` / `CANCELED`
//! - 50 ms stationary-hold keep-alive refresh so long presses do not expire
//! - Packet-loss recovery (`Move` for unseen contact -> `DOWN`, duplicate `Down` -> `UPDATE`,
//!   `Up` for unseen contact -> ignored)
//! - Clean `cancel_all()` on session reset/disconnect and handle recreation on `Rejected`

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use eternal_wire::v2::control::{TouchFrame, TouchPhase, MAX_TOUCH_CONTACTS};

use super::{desktop_pixel_to_pointer_location, CaptureGeometry, VirtualScreen};

/// How often stationary synthetic touch contacts are refreshed.
pub const TOUCH_KEEP_ALIVE: Duration = Duration::from_millis(50);

/// Cooldown before retrying `CreateSyntheticPointerDevice(PT_TOUCH)` after failure.
const CREATE_RETRY_INTERVAL: Duration = Duration::from_secs(1);

/// Default contact pressure for active touch points (Windows range: 0..=1024).
const ACTIVE_PRESSURE: u32 = 512;

/// `POINTER_FLAG_*` and `TOUCH_MASK_*` values from `winuser.h`, portable for unit tests.
/// `Win32Touch` asserts at compile time that these match the Windows SDK constants.
pub mod touch_flag {
    pub const INRANGE: u32 = 0x0000_0002;
    pub const INCONTACT: u32 = 0x0000_0004;
    pub const CONFIDENCE: u32 = 0x0000_4000;
    pub const CANCELED: u32 = 0x0000_8000;
    pub const DOWN: u32 = 0x0001_0000;
    pub const UPDATE: u32 = 0x0002_0000;
    pub const UP: u32 = 0x0004_0000;
    pub const TOUCH_MASK_CONTACTAREA: u32 = 0x0000_0001;
    pub const TOUCH_MASK_ORIENTATION: u32 = 0x0000_0002;
    pub const TOUCH_MASK_PRESSURE: u32 = 0x0000_0004;
}

/// One synthesized touch contact ready for `InjectSyntheticPointerInput`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SynthesizedContact {
    pub slot_id: u32,
    pub x: i32,
    pub y: i32,
    pub radius_x: i32,
    pub radius_y: i32,
    pub flags: u32,
    pub pressure: u32,
}

/// Result of one `InjectSyntheticPointerInput` batch call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InjectOutcome {
    Injected,
    /// `ERROR_NOT_READY` after brief retry; Windows applied nothing.
    NotReady,
    /// Any other failure; Windows cancelled all active contacts.
    Rejected,
}

/// Abstraction over the Win32 synthetic touch device API for deterministic tests.
pub trait TouchApi: std::fmt::Debug {
    type Handle: Copy + std::fmt::Debug;
    type Error: std::fmt::Display;

    fn create(&mut self, max_contacts: u32) -> Result<Self::Handle, Self::Error>;
    fn destroy(&mut self, handle: Self::Handle);
    fn inject(&mut self, handle: Self::Handle, contacts: &[SynthesizedContact]) -> InjectOutcome;
}

/// Maps normalized `[0.0, 1.0]` coordinates to desktop pixel coordinates within `rc_monitor`.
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

fn sanitize_radius(r: f32) -> i32 {
    if r.is_finite() {
        (r.round() as i32).clamp(2, 100)
    } else {
        8
    }
}

#[cfg(windows)]
mod win32 {
    use tracing::warn;
    use windows::Win32::Foundation::{ERROR_NOT_READY, POINT, RECT};
    use windows::Win32::UI::Controls::{
        CreateSyntheticPointerDevice, DestroySyntheticPointerDevice, HSYNTHETICPOINTERDEVICE,
        POINTER_FEEDBACK_DEFAULT, POINTER_TYPE_INFO, POINTER_TYPE_INFO_0,
    };
    use windows::Win32::UI::Input::Pointer::{
        InjectSyntheticPointerInput, POINTER_FLAGS, POINTER_FLAG_CANCELED,
        POINTER_FLAG_CONFIDENCE, POINTER_FLAG_DOWN, POINTER_FLAG_INCONTACT, POINTER_FLAG_INRANGE,
        POINTER_FLAG_UP, POINTER_FLAG_UPDATE, POINTER_INFO, POINTER_TOUCH_INFO,
    };
    use windows::Win32::UI::WindowsAndMessaging::PT_TOUCH;

    use super::super::pen_contact::{NotReadyRetry, RefusalLog};
    use super::{touch_flag, InjectOutcome, SynthesizedContact, TouchApi};

    const _: () = {
        assert!(POINTER_FLAG_INRANGE.0 == touch_flag::INRANGE);
        assert!(POINTER_FLAG_INCONTACT.0 == touch_flag::INCONTACT);
        assert!(POINTER_FLAG_CONFIDENCE.0 == touch_flag::CONFIDENCE);
        assert!(POINTER_FLAG_CANCELED.0 == touch_flag::CANCELED);
        assert!(POINTER_FLAG_DOWN.0 == touch_flag::DOWN);
        assert!(POINTER_FLAG_UPDATE.0 == touch_flag::UPDATE);
        assert!(POINTER_FLAG_UP.0 == touch_flag::UP);
    };

    #[derive(Debug, Clone, Copy)]
    pub struct Win32TouchHandle(HSYNTHETICPOINTERDEVICE);

    // SAFETY: HSYNTHETICPOINTERDEVICE is a process-owned User32 handle serialized
    // by exclusive `&mut self` access on the dedicated input thread.
    unsafe impl Send for Win32TouchHandle {}

    #[derive(Debug, Default)]
    pub struct Win32Touch {
        warned: RefusalLog<windows::core::HRESULT>,
        retry: NotReadyRetry,
    }

    impl TouchApi for Win32Touch {
        type Handle = Win32TouchHandle;
        type Error = windows::core::Error;

        fn create(&mut self, max_contacts: u32) -> Result<Self::Handle, Self::Error> {
            unsafe { CreateSyntheticPointerDevice(PT_TOUCH, max_contacts, POINTER_FEEDBACK_DEFAULT) }
                .map(Win32TouchHandle)
        }

        fn destroy(&mut self, handle: Self::Handle) {
            unsafe {
                DestroySyntheticPointerDevice(handle.0);
            }
        }

        fn inject(
            &mut self,
            handle: Self::Handle,
            contacts: &[SynthesizedContact],
        ) -> InjectOutcome {
            if contacts.is_empty() {
                return InjectOutcome::Injected;
            }
            let mask = touch_flag::TOUCH_MASK_CONTACTAREA
                | touch_flag::TOUCH_MASK_ORIENTATION
                | touch_flag::TOUCH_MASK_PRESSURE;
            let infos: Vec<POINTER_TYPE_INFO> = contacts
                .iter()
                .map(|c| {
                    let rc = RECT {
                        left: c.x - c.radius_x,
                        top: c.y - c.radius_y,
                        right: c.x + c.radius_x,
                        bottom: c.y + c.radius_y,
                    };
                    POINTER_TYPE_INFO {
                        r#type: PT_TOUCH,
                        Anonymous: POINTER_TYPE_INFO_0 {
                            touchInfo: POINTER_TOUCH_INFO {
                                pointerInfo: POINTER_INFO {
                                    pointerType: PT_TOUCH,
                                    pointerId: c.slot_id,
                                    pointerFlags: POINTER_FLAGS(c.flags),
                                    ptPixelLocation: POINT { x: c.x, y: c.y },
                                    ..Default::default()
                                },
                                touchFlags: 0,
                                touchMask: mask,
                                rcContact: rc,
                                rcContactRaw: rc,
                                orientation: 0,
                                pressure: c.pressure,
                            },
                        },
                    }
                })
                .collect();

            let not_ready = windows::core::HRESULT::from_win32(ERROR_NOT_READY.0);
            let result = self.retry.call(
                || unsafe { InjectSyntheticPointerInput(handle.0, &infos) },
                |err| err.code() == not_ready,
            );
            match result {
                Ok(()) => InjectOutcome::Injected,
                Err(err) => {
                    if let Some(count) = self.warned.note(err.code()) {
                        warn!(
                            %err,
                            count,
                            contacts = contacts.len(),
                            "InjectSyntheticPointerInput(PT_TOUCH) failed"
                        );
                    }
                    if err.code() == not_ready {
                        InjectOutcome::NotReady
                    } else {
                        InjectOutcome::Rejected
                    }
                }
            }
        }
    }
}

#[cfg(not(windows))]
#[derive(Debug, Default)]
pub struct NoopTouch;

#[cfg(not(windows))]
impl TouchApi for NoopTouch {
    type Handle = ();
    type Error = &'static str;

    fn create(&mut self, _max_contacts: u32) -> Result<Self::Handle, Self::Error> {
        Err("native touch requires Windows")
    }

    fn destroy(&mut self, _handle: Self::Handle) {}

    fn inject(
        &mut self,
        _handle: Self::Handle,
        _contacts: &[SynthesizedContact],
    ) -> InjectOutcome {
        InjectOutcome::Rejected
    }
}

#[cfg(windows)]
pub use win32::Win32Touch;

#[cfg(windows)]
pub type NativeTouchInjector = TouchDevice<Win32Touch>;

#[cfg(not(windows))]
pub type NativeTouchInjector = TouchDevice<NoopTouch>;

impl Default for NativeTouchInjector {
    fn default() -> Self {
        #[cfg(windows)]
        {
            Self::new(Win32Touch::default())
        }
        #[cfg(not(windows))]
        {
            Self::new(NoopTouch)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct ActiveContact {
    slot_id: u32,
    x_norm: f32,
    y_norm: f32,
    /// Last accepted coordinate in virtual-screen-relative pixels.
    last_px: (i32, i32),
    radius_x: i32,
    radius_y: i32,
}

/// Stateful multi-touch device managing up to `MAX_TOUCH_CONTACTS` simultaneous contacts.
#[derive(Debug)]
pub struct TouchDevice<A: TouchApi> {
    api: A,
    handle: Option<A::Handle>,
    active: BTreeMap<u32, ActiveContact>,
    used_slots: [bool; MAX_TOUCH_CONTACTS],
    last_injected: Option<Instant>,
    failed_at: Option<Instant>,
}

impl<A: TouchApi> TouchDevice<A> {
    pub fn new(mut api: A) -> Self {
        let handle = match api.create(MAX_TOUCH_CONTACTS as u32) {
            Ok(h) => Some(h),
            Err(err) => {
                tracing::warn!(%err, "CreateSyntheticPointerDevice(PT_TOUCH) failed");
                None
            }
        };
        let failed_at = if handle.is_none() {
            Some(Instant::now())
        } else {
            None
        };
        Self {
            api,
            handle,
            active: BTreeMap::new(),
            used_slots: [false; MAX_TOUCH_CONTACTS],
            last_injected: None,
            failed_at,
        }
    }

    pub fn available(&self) -> bool {
        self.handle.is_some()
    }

    pub fn active_count(&self) -> usize {
        self.active.len()
    }

    fn alloc_slot(used: &mut [bool; MAX_TOUCH_CONTACTS]) -> Option<u32> {
        let (idx, slot) = used.iter_mut().enumerate().find(|(_, taken)| !**taken)?;
        *slot = true;
        Some(idx as u32)
    }

    fn maybe_recreate(&mut self, now: Instant) {
        if self.handle.is_some() {
            return;
        }
        if self
            .failed_at
            .is_some_and(|at| now.saturating_duration_since(at) < CREATE_RETRY_INTERVAL)
        {
            return;
        }
        match self.api.create(MAX_TOUCH_CONTACTS as u32) {
            Ok(h) => {
                self.handle = Some(h);
                self.failed_at = None;
            }
            Err(err) => {
                tracing::warn!(%err, "Retry CreateSyntheticPointerDevice(PT_TOUCH) failed");
                self.failed_at = Some(now);
            }
        }
    }

    fn reset_after_rejection(&mut self, now: Instant) {
        self.active.clear();
        self.used_slots = [false; MAX_TOUCH_CONTACTS];
        self.last_injected = None;
        if let Some(old) = self.handle.take() {
            self.api.destroy(old);
        }
        self.failed_at = None;
        self.maybe_recreate(now);
    }

    /// Processes one `TouchFrame`, emitting a complete snapshot of all active contacts.
    pub fn inject_frame(
        &mut self,
        frame: &TouchFrame,
        rc_monitor: CaptureGeometry,
        screen: VirtualScreen,
        late: bool,
        now: Instant,
    ) {
        let has_down = frame
            .contacts
            .iter()
            .any(|c| c.phase == TouchPhase::Down);
        if self.handle.is_none() {
            if has_down && !late {
                self.maybe_recreate(now);
            }
            if self.handle.is_none() {
                return;
            }
        }

        // Deduplicate incoming contacts by contact_id (last entry wins).
        let mut incoming = BTreeMap::new();
        for c in frame.contacts.iter().take(MAX_TOUCH_CONTACTS) {
            incoming.insert(c.contact_id, *c);
        }

        let mut next_active = self.active.clone();
        let mut next_slots = self.used_slots;
        let mut batch = Vec::with_capacity(self.active.len() + incoming.len());

        for (&contact_id, c) in &incoming {
            let (dx, dy) = map_norm_to_monitor(c.x, c.y, rc_monitor);
            let (vx, vy) = desktop_pixel_to_pointer_location(dx, dy, screen);
            let rx = sanitize_radius(c.radius_x);
            let ry = sanitize_radius(c.radius_y);

            match c.phase {
                TouchPhase::Down => {
                    if late {
                        continue;
                    }
                    if let Some(prev) = next_active.get_mut(&contact_id) {
                        prev.x_norm = c.x;
                        prev.y_norm = c.y;
                        prev.last_px = (vx, vy);
                        prev.radius_x = rx;
                        prev.radius_y = ry;
                        batch.push(SynthesizedContact {
                            slot_id: prev.slot_id,
                            x: vx,
                            y: vy,
                            radius_x: rx,
                            radius_y: ry,
                            flags: touch_flag::UPDATE
                                | touch_flag::INRANGE
                                | touch_flag::INCONTACT
                                | touch_flag::CONFIDENCE,
                            pressure: ACTIVE_PRESSURE,
                        });
                    } else if let Some(slot_id) = Self::alloc_slot(&mut next_slots) {
                        next_active.insert(
                            contact_id,
                            ActiveContact {
                                slot_id,
                                x_norm: c.x,
                                y_norm: c.y,
                                last_px: (vx, vy),
                                radius_x: rx,
                                radius_y: ry,
                            },
                        );
                        batch.push(SynthesizedContact {
                            slot_id,
                            x: vx,
                            y: vy,
                            radius_x: rx,
                            radius_y: ry,
                            flags: touch_flag::DOWN
                                | touch_flag::INRANGE
                                | touch_flag::INCONTACT
                                | touch_flag::CONFIDENCE,
                            pressure: ACTIVE_PRESSURE,
                        });
                    }
                }
                TouchPhase::Move => {
                    if late {
                        continue;
                    }
                    if let Some(prev) = next_active.get_mut(&contact_id) {
                        prev.x_norm = c.x;
                        prev.y_norm = c.y;
                        prev.last_px = (vx, vy);
                        prev.radius_x = rx;
                        prev.radius_y = ry;
                        batch.push(SynthesizedContact {
                            slot_id: prev.slot_id,
                            x: vx,
                            y: vy,
                            radius_x: rx,
                            radius_y: ry,
                            flags: touch_flag::UPDATE
                                | touch_flag::INRANGE
                                | touch_flag::INCONTACT
                                | touch_flag::CONFIDENCE,
                            pressure: ACTIVE_PRESSURE,
                        });
                    } else if let Some(slot_id) = Self::alloc_slot(&mut next_slots) {
                        // Recover from a dropped UDP Down packet.
                        next_active.insert(
                            contact_id,
                            ActiveContact {
                                slot_id,
                                x_norm: c.x,
                                y_norm: c.y,
                                last_px: (vx, vy),
                                radius_x: rx,
                                radius_y: ry,
                            },
                        );
                        batch.push(SynthesizedContact {
                            slot_id,
                            x: vx,
                            y: vy,
                            radius_x: rx,
                            radius_y: ry,
                            flags: touch_flag::DOWN
                                | touch_flag::INRANGE
                                | touch_flag::INCONTACT
                                | touch_flag::CONFIDENCE,
                            pressure: ACTIVE_PRESSURE,
                        });
                    }
                }
                TouchPhase::Up | TouchPhase::Cancel => {
                    if let Some(prev) = next_active.remove(&contact_id) {
                        if (prev.slot_id as usize) < MAX_TOUCH_CONTACTS {
                            next_slots[prev.slot_id as usize] = false;
                        }
                        let flags = if c.phase == TouchPhase::Cancel {
                            touch_flag::UP | touch_flag::CANCELED
                        } else {
                            touch_flag::UP
                        };
                        // Windows requires UP/CANCELED at the exact previous contact coordinate.
                        batch.push(SynthesizedContact {
                            slot_id: prev.slot_id,
                            x: prev.last_px.0,
                            y: prev.last_px.1,
                            radius_x: prev.radius_x,
                            radius_y: prev.radius_y,
                            flags,
                            pressure: 0,
                        });
                    }
                }
            }
        }

        // Carry forward any stationary active contacts not present in this incoming frame.
        for (&contact_id, prev) in &self.active {
            if !incoming.contains_key(&contact_id) {
                batch.push(SynthesizedContact {
                    slot_id: prev.slot_id,
                    x: prev.last_px.0,
                    y: prev.last_px.1,
                    radius_x: prev.radius_x,
                    radius_y: prev.radius_y,
                    flags: touch_flag::UPDATE
                        | touch_flag::INRANGE
                        | touch_flag::INCONTACT
                        | touch_flag::CONFIDENCE,
                    pressure: ACTIVE_PRESSURE,
                });
            }
        }

        if batch.is_empty() {
            return;
        }
        batch.sort_by_key(|c| c.slot_id);

        let Some(handle) = self.handle else {
            return;
        };
        match self.api.inject(handle, &batch) {
            InjectOutcome::Injected => {
                self.active = next_active;
                self.used_slots = next_slots;
                self.last_injected = Some(now);
            }
            InjectOutcome::NotReady => {
                // Windows applied nothing; keep previous state intact.
            }
            InjectOutcome::Rejected => {
                self.reset_after_rejection(now);
            }
        }
    }

    /// Refreshes stationary active contacts so Windows does not expire a long press/hold.
    pub fn keep_alive(&mut self, rc_monitor: CaptureGeometry, screen: VirtualScreen, now: Instant) {
        if self.active.is_empty() {
            return;
        }
        if self
            .last_injected
            .is_some_and(|t| now.saturating_duration_since(t) < TOUCH_KEEP_ALIVE)
        {
            return;
        }
        let Some(handle) = self.handle else {
            return;
        };

        let mut next_active = self.active.clone();
        let mut batch = Vec::with_capacity(self.active.len());
        for prev in next_active.values_mut() {
            let (dx, dy) = map_norm_to_monitor(prev.x_norm, prev.y_norm, rc_monitor);
            let (vx, vy) = desktop_pixel_to_pointer_location(dx, dy, screen);
            prev.last_px = (vx, vy);
            batch.push(SynthesizedContact {
                slot_id: prev.slot_id,
                x: vx,
                y: vy,
                radius_x: prev.radius_x,
                radius_y: prev.radius_y,
                flags: touch_flag::UPDATE
                    | touch_flag::INRANGE
                    | touch_flag::INCONTACT
                    | touch_flag::CONFIDENCE,
                pressure: ACTIVE_PRESSURE,
            });
        }
        batch.sort_by_key(|c| c.slot_id);

        match self.api.inject(handle, &batch) {
            InjectOutcome::Injected => {
                self.active = next_active;
                self.last_injected = Some(now);
            }
            InjectOutcome::NotReady => {}
            InjectOutcome::Rejected => {
                self.reset_after_rejection(now);
            }
        }
    }

    /// Cancels all active contacts and resets slot tracking.
    pub fn cancel_all(&mut self) {
        if self.active.is_empty() {
            return;
        }
        if let Some(handle) = self.handle {
            let mut batch: Vec<SynthesizedContact> = self
                .active
                .values()
                .map(|prev| SynthesizedContact {
                    slot_id: prev.slot_id,
                    x: prev.last_px.0,
                    y: prev.last_px.1,
                    radius_x: prev.radius_x,
                    radius_y: prev.radius_y,
                    flags: touch_flag::UP | touch_flag::CANCELED,
                    pressure: 0,
                })
                .collect();
            batch.sort_by_key(|c| c.slot_id);
            let _ = self.api.inject(handle, &batch);
        }
        self.active.clear();
        self.used_slots = [false; MAX_TOUCH_CONTACTS];
        self.last_injected = None;
    }
}

impl<A: TouchApi> Drop for TouchDevice<A> {
    fn drop(&mut self) {
        self.cancel_all();
        if let Some(handle) = self.handle.take() {
            self.api.destroy(handle);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eternal_wire::v2::control::TouchContact;

    #[derive(Debug, Default)]
    struct FakeTouchApi {
        created: u32,
        destroyed: u32,
        batches: Vec<Vec<SynthesizedContact>>,
        next_outcome: Option<InjectOutcome>,
    }

    impl TouchApi for FakeTouchApi {
        type Handle = u32;
        type Error = &'static str;

        fn create(&mut self, _max_contacts: u32) -> Result<Self::Handle, Self::Error> {
            self.created += 1;
            Ok(self.created)
        }

        fn destroy(&mut self, _handle: Self::Handle) {
            self.destroyed += 1;
        }

        fn inject(
            &mut self,
            _handle: Self::Handle,
            contacts: &[SynthesizedContact],
        ) -> InjectOutcome {
            self.batches.push(contacts.to_vec());
            self.next_outcome.take().unwrap_or(InjectOutcome::Injected)
        }
    }

    const MON: CaptureGeometry = CaptureGeometry {
        left: 0,
        top: 0,
        width: 1920,
        height: 1080,
    };

    const SCREEN: VirtualScreen = VirtualScreen {
        left: 0,
        top: 0,
        width: 1920,
        height: 1080,
    };

    fn contact(id: u32, phase: TouchPhase, x: f32, y: f32) -> TouchContact {
        TouchContact {
            contact_id: id,
            phase,
            x,
            y,
            radius_x: 6.0,
            radius_y: 6.0,
        }
    }

    #[test]
    fn maps_normalized_coordinates_with_negative_virtual_origin() {
        let mon = CaptureGeometry {
            left: 0,
            top: 0,
            width: 1920,
            height: 1080,
        };
        let screen = VirtualScreen {
            left: -1920,
            top: -1080,
            width: 3840,
            height: 2160,
        };
        let (dx, dy) = map_norm_to_monitor(0.5, 0.5, mon);
        assert_eq!((dx, dy), (960, 540));
        assert_eq!(
            desktop_pixel_to_pointer_location(dx, dy, screen),
            (2880, 1620)
        );
        assert_eq!(map_norm_to_monitor(-0.5, 2.0, mon), (0, 1079));
    }

    #[test]
    fn sends_complete_active_snapshot_and_reuses_last_px_on_up() {
        let mut dev = TouchDevice::new(FakeTouchApi::default());
        let t0 = Instant::now();

        // 2 fingers down
        dev.inject_frame(
            &TouchFrame {
                timestamp_us: 1,
                contacts: vec![
                    contact(100, TouchPhase::Down, 0.2, 0.3),
                    contact(200, TouchPhase::Down, 0.7, 0.8),
                ],
            },
            MON,
            SCREEN,
            false,
            t0,
        );
        assert_eq!(dev.active_count(), 2);
        assert_eq!(dev.api.batches[0].len(), 2);
        assert_eq!(dev.api.batches[0][0].slot_id, 0);
        assert_eq!(dev.api.batches[0][1].slot_id, 1);

        // Only finger 100 lifts, with a slightly different coordinate; finger 200 is stationary.
        let orig_100 = (dev.api.batches[0][0].x, dev.api.batches[0][0].y);
        dev.inject_frame(
            &TouchFrame {
                timestamp_us: 2,
                contacts: vec![contact(100, TouchPhase::Up, 0.99, 0.99)],
            },
            MON,
            SCREEN,
            false,
            t0 + Duration::from_millis(10),
        );
        assert_eq!(dev.active_count(), 1);
        let b1 = &dev.api.batches[1];
        assert_eq!(b1.len(), 2);
        assert_eq!(b1[0].flags, touch_flag::UP);
        assert_eq!((b1[0].x, b1[0].y), orig_100);
        assert_eq!(
            b1[1].flags,
            touch_flag::UPDATE
                | touch_flag::INRANGE
                | touch_flag::INCONTACT
                | touch_flag::CONFIDENCE
        );

        // New finger 300 recycles slot 0.
        dev.inject_frame(
            &TouchFrame {
                timestamp_us: 3,
                contacts: vec![contact(300, TouchPhase::Down, 0.1, 0.1)],
            },
            MON,
            SCREEN,
            false,
            t0 + Duration::from_millis(20),
        );
        assert_eq!(dev.active_count(), 2);
        assert_eq!(dev.api.batches[2][0].slot_id, 0);
        assert_eq!(
            dev.api.batches[2][0].flags,
            touch_flag::DOWN
                | touch_flag::INRANGE
                | touch_flag::INCONTACT
                | touch_flag::CONFIDENCE
        );
    }

    #[test]
    fn handles_packet_loss_late_frames_and_keep_alive() {
        let mut dev = TouchDevice::new(FakeTouchApi::default());
        let t0 = Instant::now();

        // Unseen Move recovers as DOWN.
        dev.inject_frame(
            &TouchFrame {
                timestamp_us: 1,
                contacts: vec![contact(7, TouchPhase::Move, 0.5, 0.5)],
            },
            MON,
            SCREEN,
            false,
            t0,
        );
        assert_eq!(dev.active_count(), 1);
        assert_eq!(
            dev.api.batches[0][0].flags,
            touch_flag::DOWN
                | touch_flag::INRANGE
                | touch_flag::INCONTACT
                | touch_flag::CONFIDENCE
        );

        // Duplicate Down becomes UPDATE.
        dev.inject_frame(
            &TouchFrame {
                timestamp_us: 2,
                contacts: vec![contact(7, TouchPhase::Down, 0.5, 0.5)],
            },
            MON,
            SCREEN,
            false,
            t0 + Duration::from_millis(5),
        );
        assert_eq!(
            dev.api.batches[1][0].flags,
            touch_flag::UPDATE
                | touch_flag::INRANGE
                | touch_flag::INCONTACT
                | touch_flag::CONFIDENCE
        );

        // Late Down/Move are dropped.
        let before = dev.api.batches.len();
        dev.inject_frame(
            &TouchFrame {
                timestamp_us: 3,
                contacts: vec![contact(99, TouchPhase::Down, 0.1, 0.1)],
            },
            MON,
            SCREEN,
            true,
            t0 + Duration::from_millis(10),
        );
        assert_eq!(dev.active_count(), 1);
        assert_eq!(
            dev.api.batches[before][0].slot_id, 0,
            "stationary contact stays active"
        );

        // keep_alive refreshes after 50 ms.
        let before_ka = dev.api.batches.len();
        dev.keep_alive(MON, SCREEN, t0 + Duration::from_millis(20));
        assert_eq!(dev.api.batches.len(), before_ka);
        dev.keep_alive(MON, SCREEN, t0 + Duration::from_millis(80));
        assert_eq!(dev.api.batches.len(), before_ka + 1);

        // Late Up still releases held contact.
        dev.inject_frame(
            &TouchFrame {
                timestamp_us: 4,
                contacts: vec![contact(7, TouchPhase::Up, 0.5, 0.5)],
            },
            MON,
            SCREEN,
            true,
            t0 + Duration::from_millis(90),
        );
        assert_eq!(dev.active_count(), 0);
    }

    #[test]
    fn cancel_all_and_rejection_reset_device() {
        let mut dev = TouchDevice::new(FakeTouchApi::default());
        let t0 = Instant::now();

        dev.inject_frame(
            &TouchFrame {
                timestamp_us: 1,
                contacts: vec![contact(1, TouchPhase::Down, 0.3, 0.3)],
            },
            MON,
            SCREEN,
            false,
            t0,
        );
        assert_eq!(dev.active_count(), 1);

        dev.api.next_outcome = Some(InjectOutcome::Rejected);
        dev.inject_frame(
            &TouchFrame {
                timestamp_us: 2,
                contacts: vec![contact(1, TouchPhase::Move, 0.4, 0.4)],
            },
            MON,
            SCREEN,
            false,
            t0 + Duration::from_millis(10),
        );
        assert_eq!(dev.active_count(), 0);
        assert_eq!(dev.api.destroyed, 1);
        assert_eq!(dev.api.created, 2);

        dev.inject_frame(
            &TouchFrame {
                timestamp_us: 3,
                contacts: vec![contact(2, TouchPhase::Down, 0.2, 0.2)],
            },
            MON,
            SCREEN,
            false,
            t0 + Duration::from_millis(20),
        );
        assert_eq!(dev.active_count(), 1);
        dev.cancel_all();
        assert_eq!(dev.active_count(), 0);
        assert_eq!(
            dev.api.batches.last().unwrap()[0].flags,
            touch_flag::UP | touch_flag::CANCELED
        );
    }

    #[test]
    fn supports_ten_simultaneous_contacts_and_ignores_eleventh() {
        let mut dev = TouchDevice::new(FakeTouchApi::default());
        let t0 = Instant::now();
        let contacts: Vec<TouchContact> = (1..=10)
            .map(|i| contact(i, TouchPhase::Down, i as f32 * 0.08, 0.5))
            .collect();
        dev.inject_frame(
            &TouchFrame {
                timestamp_us: 1,
                contacts,
            },
            MON,
            SCREEN,
            false,
            t0,
        );
        assert_eq!(dev.active_count(), MAX_TOUCH_CONTACTS);
        assert_eq!(dev.api.batches[0].len(), MAX_TOUCH_CONTACTS);

        // An 11th simultaneous contact is dropped cleanly without disturbing active slots.
        dev.inject_frame(
            &TouchFrame {
                timestamp_us: 2,
                contacts: vec![contact(11, TouchPhase::Down, 0.9, 0.5)],
            },
            MON,
            SCREEN,
            false,
            t0 + Duration::from_millis(10),
        );
        assert_eq!(dev.active_count(), MAX_TOUCH_CONTACTS);
    }
}
