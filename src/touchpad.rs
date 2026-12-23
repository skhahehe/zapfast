//! Fingers on a Windows precision touchpad. Its scrolling arrives as plain
//! wheel messages, which neither say when the fingers lift nor tell the
//! coasting that follows from the fingers' own travel.

/// The latest scroll touch, with at least two fingers.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Touch {
    /// Counts up from 1 with every touch.
    pub id: u32,
    pub down: bool,
}

/// The latest scroll touch, or `None` where the platform reports the phases
/// itself or no touchpad has reported yet.
pub fn touch() -> Option<Touch> {
    #[cfg(windows)]
    {
        native::touch()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

#[cfg(windows)]
pub use native::watch;

/// Follows the touchpad's reports.
#[cfg(any(windows, test))]
struct Contacts {
    /// The most fingers one report held. Some touchpads send a report per
    /// finger, so theirs never hold two.
    most: usize,
    touch: Option<Touch>,
}

#[cfg(any(windows, test))]
impl Contacts {
    /// Takes in a report of `fingers` touching, returning whether they lifted.
    fn report(&mut self, fingers: usize) -> bool {
        self.most = self.most.max(fingers);
        let down = fingers > 0 && fingers >= self.most.min(2);
        let was = self.touch.is_some_and(|touch| touch.down);
        if down != was {
            let id = self.touch.map_or(0, |touch| touch.id);
            let id = if down { id.wrapping_add(1) } else { id };
            self.touch = Some(Touch { id, down });
        }
        was && !down
    }
}

#[cfg(windows)]
mod native {
    use std::ffi::c_void;
    use std::mem::{offset_of, size_of};
    use std::sync::{Mutex, OnceLock};

    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows::Win32::Devices::HumanInterfaceDevice::{
        HIDP_STATUS_SUCCESS, HidP_GetUsagesEx, HidP_Input, PHIDP_PREPARSED_DATA, USAGE_AND_PAGE,
    };
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::UI::Input::{
        GetRawInputData, GetRawInputDeviceInfoW, HRAWINPUT, RAWHID, RAWINPUT, RAWINPUTDEVICE,
        RAWINPUTDEVICE_FLAGS, RAWINPUTHEADER, RID_INPUT, RIDI_PREPARSEDDATA, RIM_TYPEHID,
        RegisterRawInputDevices,
    };
    use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
    use windows::Win32::UI::WindowsAndMessaging::{WM_INPUT, WM_KILLFOCUS, WM_NCDESTROY};

    use super::{Contacts, Touch};

    const DIGITIZER: u16 = 0x0d;
    const TOUCH_PAD: u16 = 0x05;
    const TIP_SWITCH: u16 = 0x42;
    const SUBCLASS: usize = 0x5a46_5450;

    static CONTACTS: Mutex<Contacts> = Mutex::new(Contacts {
        most: 0,
        touch: None,
    });
    static CONTEXT: OnceLock<egui::Context> = OnceLock::new();
    /// The window last asked for touchpad input.
    static WATCHED: Mutex<isize> = Mutex::new(0);

    pub fn touch() -> Option<Touch> {
        CONTACTS.lock().unwrap_or_else(|p| p.into_inner()).touch
    }

    fn report(fingers: usize) {
        let lifted = CONTACTS
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .report(fingers);
        // Nothing else wakes the window when resting fingers lift.
        if lifted && let Some(ctx) = CONTEXT.get() {
            ctx.request_repaint();
        }
    }

    /// Follows the touchpad while `frame`'s window has the focus.
    pub fn watch(frame: &eframe::Frame, ctx: &egui::Context) {
        let Ok(handle) = frame.window_handle() else {
            return;
        };
        let RawWindowHandle::Win32(handle) = handle.as_raw() else {
            return;
        };
        let window = handle.hwnd.get();
        let mut watched = WATCHED.lock().unwrap_or_else(|p| p.into_inner());
        if std::mem::replace(&mut *watched, window) == window {
            return;
        }
        let _ = CONTEXT.set(ctx.clone());
        let window = HWND(window as *mut _);
        let device = RAWINPUTDEVICE {
            usUsagePage: DIGITIZER,
            usUsage: TOUCH_PAD,
            dwFlags: RAWINPUTDEVICE_FLAGS(0),
            hwndTarget: window,
        };
        // SAFETY: The live window belongs to this thread, and the subclass
        // removes itself as the window goes.
        unsafe {
            if !SetWindowSubclass(window, Some(window_proc), SUBCLASS, 0).as_bool() {
                log::warn!("could not follow the touchpad's fingers");
            } else if let Err(error) =
                RegisterRawInputDevices(&[device], size_of::<RAWINPUTDEVICE>() as u32)
            {
                log::warn!("could not follow the touchpad's fingers: {error}");
            }
        }
    }

    unsafe extern "system" fn window_proc(
        window: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        _: usize,
        _: usize,
    ) -> LRESULT {
        match message {
            WM_INPUT => {
                for fingers in fingers(HRAWINPUT(lparam.0 as *mut c_void)).unwrap_or_default() {
                    report(fingers);
                }
            }
            // The lift goes to the window that has the focus by then.
            WM_KILLFOCUS => report(0),
            WM_NCDESTROY => {
                // SAFETY: Removes this subclass from its own window.
                let _ = unsafe { RemoveWindowSubclass(window, Some(window_proc), SUBCLASS) };
            }
            _ => {}
        }
        // SAFETY: Passes the message on unchanged.
        unsafe { DefSubclassProc(window, message, wparam, lparam) }
    }

    /// How many fingers touch in each report of a touchpad's `input`.
    fn fingers(input: HRAWINPUT) -> Option<Vec<usize>> {
        const DATA: usize = offset_of!(RAWINPUT, data) + offset_of!(RAWHID, bRawData);
        let header_size = size_of::<RAWINPUTHEADER>() as u32;
        let mut size = 0;
        // SAFETY: Asks only for the size.
        unsafe { GetRawInputData(input, RID_INPUT, None, &mut size, header_size) };
        // Aligned for the header, and never smaller than the union read below.
        let mut buffer = vec![0_u64; (size as usize).max(size_of::<RAWINPUT>()).div_ceil(8)];
        // SAFETY: The buffer holds at least `size` bytes.
        let read = unsafe {
            let data = Some(buffer.as_mut_ptr().cast());
            GetRawInputData(input, RID_INPUT, data, &mut size, header_size)
        };
        if read == u32::MAX || read == 0 {
            return None;
        }
        // SAFETY: Aligned, initialized and at least as large as RAWINPUT.
        let raw = unsafe { &*buffer.as_ptr().cast::<RAWINPUT>() };
        if raw.header.dwType != RIM_TYPEHID.0 {
            return None;
        }
        // SAFETY: The type says the union holds a HID report.
        let (length, count) = unsafe { (raw.data.hid.dwSizeHid, raw.data.hid.dwCount) };
        let (length, count) = (length as usize, count as usize);
        // SAFETY: Views the initialized buffer as bytes.
        let bytes =
            unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), buffer.len() * 8) };
        let reports = bytes.get(DATA..DATA.checked_add(length.checked_mul(count)?)?)?;
        if length == 0 {
            return None;
        }

        let device = Some(raw.header.hDevice);
        let mut size = 0;
        // SAFETY: Asks only for the size.
        unsafe { GetRawInputDeviceInfoW(device, RIDI_PREPARSEDDATA, None, &mut size) };
        let mut layout = vec![0_u64; (size as usize).div_ceil(8)];
        // SAFETY: The buffer holds at least `size` bytes.
        let read = unsafe {
            let data = Some(layout.as_mut_ptr().cast());
            GetRawInputDeviceInfoW(device, RIDI_PREPARSEDDATA, data, &mut size)
        };
        if read == u32::MAX || read == 0 {
            return None;
        }
        let layout = PHIDP_PREPARSED_DATA(layout.as_ptr() as isize);
        reports
            .chunks_exact(length)
            .map(|report| {
                let mut pressed = [USAGE_AND_PAGE::default(); 64];
                let mut count = pressed.len() as u32;
                // SAFETY: `count` is the list's length, and the layout is the
                // reporting device's own and outlives the call.
                let status = unsafe {
                    let list = pressed.as_mut_ptr();
                    HidP_GetUsagesEx(HidP_Input, None, list, &mut count, layout, report)
                };
                (status == HIDP_STATUS_SUCCESS).then(|| {
                    pressed[..count as usize]
                        .iter()
                        .filter(|usage| usage.UsagePage == DIGITIZER && usage.Usage == TIP_SWITCH)
                        .count()
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lifts(contacts: &mut Contacts, reports: &[usize]) -> usize {
        reports.iter().filter(|n| contacts.report(**n)).count()
    }

    #[test]
    fn a_touch_lasts_until_a_finger_lifts() {
        let mut contacts = Contacts {
            most: 0,
            touch: None,
        };
        assert_eq!(lifts(&mut contacts, &[0]), 0);
        assert_eq!(contacts.touch, None);
        assert_eq!(lifts(&mut contacts, &[1, 2, 2, 2]), 0, "resting fingers");
        assert_eq!(contacts.touch, Some(Touch { id: 1, down: true }));
        assert_eq!(lifts(&mut contacts, &[1, 0]), 1);
        assert_eq!(contacts.touch, Some(Touch { id: 1, down: false }));
        assert_eq!(lifts(&mut contacts, &[1, 1, 0]), 0, "one finger points");
        lifts(&mut contacts, &[2]);
        assert_eq!(contacts.touch, Some(Touch { id: 2, down: true }));
    }

    #[test]
    fn a_touchpad_reporting_one_finger_at_a_time_still_touches() {
        let mut contacts = Contacts {
            most: 0,
            touch: None,
        };
        assert_eq!(lifts(&mut contacts, &[1, 1, 1, 1]), 0);
        assert_eq!(contacts.touch, Some(Touch { id: 1, down: true }));
        assert_eq!(lifts(&mut contacts, &[0, 0]), 1);
    }
}
