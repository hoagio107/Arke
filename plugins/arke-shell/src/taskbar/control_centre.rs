//! Control Centre & Clock/Calendar backend:
//! - Windows CoreAudio master volume & mute (`IMMDeviceEnumerator` / `IAudioEndpointVolume`).
//! - Battery / AC status (`GetSystemPowerStatus`).
//! - Removable / optical ejectable drives (`arke_platform::windows::eject`).
//! - Local clock + pure calendar month grid model (`jiff`).

use std::path::PathBuf;

/// Live snapshot of system quick controls polled off the UI thread.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SystemStatus {
    /// Master speaker volume percentage (`0..=100`), `None` if no audio endpoint exists.
    pub(crate) volume_pct: Option<u8>,
    /// Whether master audio output is muted.
    pub(crate) muted: bool,
    /// Battery charge percentage (`0..=100`), `None` on desktop PCs without a battery.
    pub(crate) battery_pct: Option<u8>,
    /// Whether AC wall power is connected.
    pub(crate) on_ac_power: bool,
    /// Formatted local time string (e.g. `"19:45"`).
    pub(crate) time_str: String,
    /// Formatted local short date string (e.g. `"14/12/2026"`).
    pub(crate) date_str: String,
    /// Formatted full local date heading for the Calendar flyout.
    pub(crate) full_date: String,
    /// Ejectable drives (`("E:\\", "USB Drive (E:)")`).
    pub(crate) ejectable_drives: Vec<(PathBuf, String)>,
}

/// Pure calendar month grid for the Clock/Calendar flyout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CalendarMonth {
    /// Month/year title (e.g. `"December 2026"`).
    pub(crate) heading: String,
    /// 1-based current day of month (highlighted when matching).
    pub(crate) today_day: i8,
    /// Leading empty cells before day 1 (`0 = Mon .. 6 = Sun`).
    pub(crate) leading_blanks: usize,
    /// Total days in this month (`28..=31`).
    pub(crate) days_in_month: i8,
}

/// Builds the local calendar month grid shifted by `month_offset` months (`0` = current month).
#[must_use]
pub(crate) fn calendar_month_with_offset(month_offset: i32) -> CalendarMonth {
    let today = jiff::Zoned::now().date();
    let total_months = i32::from(today.year()) * 12 + (i32::from(today.month()) - 1) + month_offset;
    let year = i16::try_from(total_months.div_euclid(12)).unwrap_or_else(|_| today.year());
    let month = i8::try_from(total_months.rem_euclid(12) + 1).unwrap_or_else(|_| today.month());
    let today_day = if year == today.year() && month == today.month() {
        today.day()
    } else {
        0
    };
    calendar_month_for(year, month, today_day)
}

/// Pure constructor for a [`CalendarMonth`] given `(year, month, today_day)`.
#[must_use]
pub(crate) fn calendar_month_for(year: i16, month: i8, today_day: i8) -> CalendarMonth {
    let Ok(first) = jiff::civil::Date::new(year, month, 1) else {
        return CalendarMonth {
            heading: format!("{year}-{month:02}"),
            today_day,
            leading_blanks: 0,
            days_in_month: 30,
        };
    };
    let month_name = match month {
        1 => "January",
        2 => "February",
        3 => "March",
        4 => "April",
        5 => "May",
        6 => "June",
        7 => "July",
        8 => "August",
        9 => "September",
        10 => "October",
        11 => "November",
        12 => "December",
        _ => "",
    };
    let leading_blanks = usize::try_from(first.weekday().to_monday_zero_offset()).unwrap_or(0);
    CalendarMonth {
        heading: format!("{month_name} {year}"),
        today_day,
        leading_blanks,
        days_in_month: first.days_in_month(),
    }
}

/// Polls local clock, audio volume/mute, battery status, and ejectable drives off the UI thread.
#[must_use]
pub(crate) fn poll_system_status() -> SystemStatus {
    let now = jiff::Zoned::now();
    let time_str = now.strftime("%H:%M").to_string();
    let date_str = now.strftime("%d/%m/%Y").to_string();
    let full_date = now.strftime("%A, %d %B %Y").to_string();

    #[cfg(windows)]
    let (volume_pct, muted, battery_pct, on_ac_power, ejectable_drives) = {
        let (vol, mut_state) = read_audio_endpoint().unwrap_or((None, false));
        let (bat, ac) = read_power_status();
        let drives = list_ejectable_drives();
        (vol, mut_state, bat, ac, drives)
    };
    #[cfg(not(windows))]
    let (volume_pct, muted, battery_pct, on_ac_power, ejectable_drives) =
        (None, false, None, true, Vec::new());

    SystemStatus {
        volume_pct,
        muted,
        battery_pct,
        on_ac_power,
        time_str,
        date_str,
        full_date,
        ejectable_drives,
    }
}

/// Adjusts master output volume to `pct` (`0..=100`) off the UI thread.
pub(crate) fn set_master_volume_async(pct: u8) {
    arke_platform::spawn_thread("shell-audio-set", move || {
        #[cfg(windows)]
        let _ = write_audio_volume(pct.min(100));
        #[cfg(not(windows))]
        let _ = pct;
    });
}

/// Toggles master output mute off the UI thread.
pub(crate) fn toggle_master_mute_async(mute: bool) {
    arke_platform::spawn_thread("shell-audio-mute", move || {
        #[cfg(windows)]
        let _ = write_audio_mute(mute);
        #[cfg(not(windows))]
        let _ = mute;
    });
}

/// Safely ejects a removable or optical drive via `arke-platform` off the UI thread.
pub(crate) fn eject_drive_async(root: PathBuf, on_done: flume::Sender<Result<String, String>>) {
    arke_platform::spawn_thread("shell-eject", move || {
        #[cfg(windows)]
        {
            let res = arke_platform::windows::eject::eject_drive(&root, &|_| None)
                .map(|()| format!("Safely removed {}", root.display()))
                .map_err(|err| format!("Could not eject {}: {err}", root.display()));
            let _ = on_done.try_send(res);
        }
        #[cfg(not(windows))]
        {
            let _ = (root, on_done);
        }
    });
}

#[cfg(windows)]
fn with_audio_endpoint<R>(
    f: impl FnOnce(&windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume) -> Option<R>,
) -> Option<R> {
    use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
    use windows::Win32::Media::Audio::{
        IMMDeviceEnumerator, MMDeviceEnumerator, eConsole, eRender,
    };
    use windows::Win32::System::Com::{
        CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
    };

    // SAFETY: initializes COM on this worker thread; balanced with `CoUninitialize`.
    let com_ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
    let res = (|| {
        // SAFETY: standard CoreAudio device enumerator creation.
        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.ok()?;
        // SAFETY: querying default audio render endpoint.
        let device = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }.ok()?;
        // SAFETY: activating `IAudioEndpointVolume` on the default render device.
        let ep: IAudioEndpointVolume = unsafe { device.Activate(CLSCTX_ALL, None) }.ok()?;
        f(&ep)
    })();
    if com_ok {
        // SAFETY: balances successful `CoInitializeEx` above.
        unsafe { CoUninitialize() };
    }
    res
}

#[cfg(windows)]
fn read_audio_endpoint() -> Option<(Option<u8>, bool)> {
    with_audio_endpoint(|ep| {
        // SAFETY: valid CoreAudio COM pointer.
        let scalar = unsafe { ep.GetMasterVolumeLevelScalar() }.ok()?;
        // SAFETY: valid CoreAudio COM pointer.
        let muted = unsafe { ep.GetMute() }.ok()?.as_bool();
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "scalar volume is clamped into 0.0..=1.0 before multiplying by 100"
        )]
        let pct = (scalar.clamp(0.0, 1.0) * 100.0).round() as u8;
        Some((Some(pct), muted))
    })
}

#[cfg(windows)]
fn write_audio_volume(pct: u8) -> Option<()> {
    with_audio_endpoint(|ep| {
        let scalar = f32::from(pct.min(100)) / 100.0;
        // SAFETY: valid CoreAudio COM pointer and null event context.
        unsafe { ep.SetMasterVolumeLevelScalar(scalar, std::ptr::null()) }.ok()?;
        Some(())
    })
}

#[cfg(windows)]
fn write_audio_mute(mute: bool) -> Option<()> {
    with_audio_endpoint(|ep| {
        // SAFETY: valid CoreAudio COM pointer and null event context.
        unsafe { ep.SetMute(mute, std::ptr::null()) }.ok()?;
        Some(())
    })
}

#[cfg(windows)]
fn read_power_status() -> (Option<u8>, bool) {
    use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};

    let mut sps = SYSTEM_POWER_STATUS::default();
    // SAFETY: `sps` is a valid writable `SYSTEM_POWER_STATUS` on the stack.
    if unsafe { GetSystemPowerStatus(&raw mut sps) }.is_err() {
        return (None, true);
    }
    let has_battery = (sps.BatteryFlag & 128) == 0 && sps.BatteryLifePercent <= 100;
    let pct = has_battery.then_some(sps.BatteryLifePercent);
    let ac = sps.ACLineStatus != 0;
    (pct, ac)
}

#[cfg(windows)]
fn list_ejectable_drives() -> Vec<(PathBuf, String)> {
    let mask = arke_platform::windows::listed_drives();
    let mut out = Vec::new();
    for i in 0..26u8 {
        if (mask & (1 << i)) == 0 {
            continue;
        }
        let letter = char::from(b'A' + i);
        let root = PathBuf::from(format!("{letter}:\\"));
        if arke_platform::windows::eject::is_ejectable(&root) {
            out.push((root, format!("Removable / Media ({letter}:)")));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calendar_month_grid_computes_exact_days_and_offset() {
        // December 2026 starts on Tuesday (Monday-zero offset = 1) and has 31 days.
        let m = calendar_month_for(2026, 12, 14);
        assert_eq!(m.heading, "December 2026");
        assert_eq!(m.leading_blanks, 1);
        assert_eq!(m.days_in_month, 31);
        assert_eq!(m.today_day, 14);
    }
}
