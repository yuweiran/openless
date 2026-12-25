use std::sync::{Mutex, OnceLock};

struct MuteController<G> {
    active_count: usize,
    guard: Option<G>,
}

impl<G> Default for MuteController<G> {
    fn default() -> Self {
        Self {
            active_count: 0,
            guard: None,
        }
    }
}

impl<G> MuteController<G> {
    fn acquire<E>(&mut self, activate: impl FnOnce() -> Result<G, E>) -> Result<(), E> {
        if self.active_count == 0 {
            let guard = activate()?;
            self.guard = Some(guard);
        }
        self.active_count += 1;
        Ok(())
    }

    fn release(&mut self) -> Option<G> {
        if self.active_count == 0 {
            return None;
        }
        self.active_count -= 1;
        if self.active_count == 0 {
            self.guard.take()
        } else {
            None
        }
    }
}

fn mute_controller() -> &'static Mutex<MuteController<platform::PlatformMuteGuard>> {
    static CONTROLLER: OnceLock<Mutex<MuteController<platform::PlatformMuteGuard>>> =
        OnceLock::new();
    CONTROLLER.get_or_init(|| Mutex::new(MuteController::default()))
}

pub struct AudioMuteGuard {
    active: bool,
}

impl AudioMuteGuard {
    pub fn activate() -> Result<Self, String> {
        let mut controller = mute_controller()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        controller.acquire(platform::activate)?;
        Ok(Self { active: true })
    }
}

impl Drop for AudioMuteGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        // A new recording must see the restored state, not our temporary mute.
        let mut controller = mute_controller()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(guard) = controller.release() {
            guard.restore();
        }
    }
}

mod platform {
    use windows::core::{Result as WinResult, HSTRING};
    use windows::Win32::Foundation::{E_POINTER, RPC_E_CHANGED_MODE};
    use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
    use windows::Win32::Media::Audio::{
        eRender, IMMDeviceEnumerator, MMDeviceEnumerator, DEVICE_STATE_ACTIVE,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
        COINIT_APARTMENTTHREADED,
    };

    // Only owned IDs can cross apartments. Never unmute an endpoint we didn't mute.
    pub struct PlatformMuteGuard {
        changed: Vec<HSTRING>,
    }

    trait Volume {
        fn muted(&self) -> WinResult<bool>;
        fn set_muted(&self, muted: bool) -> WinResult<()>;
    }

    impl Volume for IAudioEndpointVolume {
        fn muted(&self) -> WinResult<bool> {
            unsafe { self.GetMute().map(|value| value.as_bool()) }
        }

        fn set_muted(&self, muted: bool) -> WinResult<()> {
            unsafe { self.SetMute(muted, std::ptr::null()) }
        }
    }

    pub fn activate() -> Result<PlatformMuteGuard, String> {
        with_enumerator(|enumerator| unsafe {
            // Meeting apps may route to a different device than the default speakers.
            let devices = enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
            PlatformMuteGuard::mute_all((0..devices.GetCount()?).map(|index| {
                let device = devices.Item(index)?;
                let raw = device.GetId()?;
                if raw.is_null() {
                    return Err(E_POINTER.into());
                }
                // GetId uses the COM task allocator. Free it even if the copy fails.
                let id = raw.to_hstring();
                CoTaskMemFree(Some(raw.as_ptr().cast()));
                let id = id?;
                let endpoint: IAudioEndpointVolume = device.Activate(CLSCTX_ALL, None)?;
                Ok((id, endpoint))
            }))
        })
        .map_err(|error| format!("mute playback devices: {error}"))
    }

    impl PlatformMuteGuard {
        fn mute_all<V: Volume>(
            devices: impl Iterator<Item = WinResult<(HSTRING, V)>>,
        ) -> WinResult<Self> {
            let mut changed = Vec::with_capacity(devices.size_hint().0);
            for device in devices {
                let result = device.and_then(|(id, volume)| {
                    if !volume.muted()? {
                        volume.set_muted(true)?;
                        changed.push((id, volume));
                    }
                    Ok(())
                });
                if let Err(error) = result {
                    // The device that failed may be the conference speaker.
                    // Roll back before reporting failure to the capture adapter.
                    for (_, volume) in changed {
                        if let Err(err) = volume.set_muted(false) {
                            log::warn!("[audio-mute] rollback playback device failed: {err}");
                        }
                    }
                    return Err(error);
                }
            }
            Ok(Self {
                changed: changed.into_iter().map(|(id, _)| id).collect(),
            })
        }

        pub fn restore(self) {
            if self.changed.is_empty() {
                return;
            }
            if let Err(error) = with_enumerator(|enumerator| {
                self.restore_with(|id| unsafe {
                    enumerator
                        .GetDevice(id)?
                        .Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None)
                });
                Ok(())
            }) {
                log::warn!("[audio-mute] cannot reopen playback devices: {error}");
            }
        }

        fn restore_with<V: Volume>(self, mut open: impl FnMut(&HSTRING) -> WinResult<V>) {
            for id in &self.changed {
                if let Err(error) = open(id).and_then(|volume| volume.set_muted(false)) {
                    log::warn!("[audio-mute] restore playback device failed: {error}");
                }
            }
        }
    }

    fn with_enumerator<T>(f: impl FnOnce(&IMMDeviceEnumerator) -> WinResult<T>) -> WinResult<T> {
        struct Apartment(bool);
        impl Drop for Apartment {
            fn drop(&mut self) {
                if self.0 {
                    unsafe { CoUninitialize() };
                }
            }
        }
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if hr != RPC_E_CHANGED_MODE {
            hr.ok()?;
        }
        let _apartment = Apartment(hr.is_ok());
        let enumerator = unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
        f(&enumerator)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::cell::Cell;
        use windows::Win32::Foundation::E_FAIL;

        struct MockVolume {
            muted: Cell<bool>,
            writable: bool,
        }

        impl Volume for &MockVolume {
            fn muted(&self) -> WinResult<bool> {
                Ok(self.muted.get())
            }

            fn set_muted(&self, muted: bool) -> WinResult<()> {
                if !self.writable {
                    return Err(E_FAIL.into());
                }
                assert_ne!(self.muted.replace(muted), muted);
                Ok(())
            }
        }

        #[test]
        fn mute_all_outputs_and_restore_only_successful_changes_by_id() {
            let output = |muted, writable| MockVolume {
                muted: Cell::new(muted),
                writable,
            };
            let speakers = output(false, true);
            let headset = output(false, true);
            let silent = output(true, true);
            let unplugged = output(false, true);
            let guard = PlatformMuteGuard::mute_all(
                [
                    Ok(("speakers".into(), &speakers)),
                    Ok(("silent".into(), &silent)),
                    Ok(("usb".into(), &unplugged)),
                    Ok(("headset".into(), &headset)),
                ]
                .into_iter(),
            )
            .unwrap();
            assert!(speakers.muted.get() && headset.muted.get() && silent.muted.get());
            assert!(unplugged.muted.get());
            guard.restore_with(|id| match id.to_string_lossy().as_str() {
                "speakers" => Ok(&speakers),
                "usb" => Err(E_FAIL.into()), // unplugged during recording
                "headset" => Ok(&headset),
                _ => panic!("attempted to unmute an unchanged device"),
            });
            assert!(!speakers.muted.get() && !headset.muted.get() && silent.muted.get());
        }

        #[test]
        fn failed_conference_output_rolls_back_other_outputs() {
            let speakers = MockVolume {
                muted: Cell::new(false),
                writable: true,
            };
            let failed = MockVolume {
                muted: Cell::new(false),
                writable: false,
            };
            let devices = [
                Ok(("speakers".into(), &speakers)),
                Ok(("failed".into(), &failed)),
            ];
            assert!(PlatformMuteGuard::mute_all(devices.into_iter()).is_err());
            assert!(!speakers.muted.get() && !failed.muted.get());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mute_controller_refcounts_overlapping_recordings_without_duplicate_activation() {
        let mut controller = MuteController::<usize>::default();
        let mut activations = 0usize;

        controller
            .acquire(|| -> Result<usize, String> {
                activations += 1;
                Ok(activations)
            })
            .unwrap();
        assert_eq!(activations, 1);

        controller
            .acquire(|| -> Result<usize, String> {
                activations += 1;
                Ok(activations)
            })
            .unwrap();
        assert_eq!(activations, 1);

        assert_eq!(controller.release(), None);
        assert_eq!(controller.release(), Some(1));
        assert_eq!(controller.release(), None);
    }

    #[test]
    fn mute_controller_failed_activation_does_not_leak_refcount() {
        let mut controller = MuteController::<usize>::default();
        assert!(controller.acquire(|| Err::<usize, _>("boom")).is_err());
        assert_eq!(controller.active_count, 0);
        assert_eq!(controller.release(), None);
    }
}
