//! Windows taskbar progress bar (`ITaskbarList3`), driven by OSC 9;4 and OSC 7501 progress reports.

use inal_term::ProgressState;

/// Updates the taskbar progress indicator on `hwnd`.
pub fn set_progress(hwnd: isize, state: ProgressState) {
    #[cfg(windows)]
    {
        if hwnd == 0 {
            return;
        }
        use std::cell::RefCell;
        use windows::Win32::Foundation::HWND;
        use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx};
        use windows::Win32::UI::Shell::{
            ITaskbarList3, TBPF_ERROR, TBPF_INDETERMINATE, TBPF_NOPROGRESS, TBPF_NORMAL, TBPF_PAUSED, TaskbarList,
        };

        thread_local! {
            static TASKBAR: RefCell<Option<Option<ITaskbarList3>>> = const { RefCell::new(None) };
        }

        TASKBAR.with(|slot| {
            let mut slot = slot.borrow_mut();
            let list = slot.get_or_insert_with(|| unsafe {
                let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
                let tb: ITaskbarList3 = CoCreateInstance(&TaskbarList, None, CLSCTX_INPROC_SERVER).ok()?;
                tb.HrInit().ok()?;
                Some(tb)
            });
            let Some(tb) = list.as_ref() else { return };
            let hwnd = HWND(hwnd as *mut _);
            unsafe {
                match state {
                    ProgressState::None => {
                        let _ = tb.SetProgressState(hwnd, TBPF_NOPROGRESS);
                    }
                    ProgressState::Normal(pct) => {
                        let _ = tb.SetProgressState(hwnd, TBPF_NORMAL);
                        let _ = tb.SetProgressValue(hwnd, pct.min(100) as u64, 100);
                    }
                    ProgressState::Error(pct) => {
                        let _ = tb.SetProgressState(hwnd, TBPF_ERROR);
                        let _ = tb.SetProgressValue(hwnd, if pct == 0 { 100 } else { pct.min(100) as u64 }, 100);
                    }
                    ProgressState::Indeterminate => {
                        let _ = tb.SetProgressState(hwnd, TBPF_INDETERMINATE);
                    }
                    ProgressState::Paused(pct) => {
                        let _ = tb.SetProgressState(hwnd, TBPF_PAUSED);
                        let _ = tb.SetProgressValue(hwnd, pct.min(100) as u64, 100);
                    }
                }
            }
        });
    }
    #[cfg(not(windows))]
    {
        let _ = (hwnd, state);
    }
}
