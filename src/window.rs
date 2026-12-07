//! 隐藏系统标题栏，以及右上角的最小化、最大化按钮。
//!
//! cpui 0.1.3 提供了拖动窗口和关闭窗口的方法，但不能隐藏系统标题栏，也没有最小化和最大化。
//! 这里在 Windows 上直接调用系统接口来实现这三件事；其他系统上保留系统标题栏，也不显示这两个按钮。

/// 当前系统是否支持隐藏标题栏以及最小化、最大化按钮。
pub fn supports_controls() -> bool {
    cfg!(windows)
}

/// 去掉窗口的系统标题栏，并让自绘标题栏贴到窗口顶边。
///
/// 窗口库在有些时候（例如显示缩放比例变化时）会把系统标题栏加回来，所以每次绘制都调用它，
/// 由它检查并按需去掉。返回标题栏当前是否已经去掉；窗口还没显示出来时返回 `false`。
pub fn ensure_no_title_bar() -> bool {
    #[cfg(windows)]
    if let Some(window) = main_window() {
        // SAFETY: 参数都来自同一个有效的窗口句柄，或是不涉及内存的常量。
        unsafe {
            use windows_sys::Win32::UI::Shell::SetWindowSubclass;
            use windows_sys::Win32::UI::WindowsAndMessaging::*;
            let style = GetWindowLongPtrW(window, GWL_STYLE);
            if style & WS_CAPTION as isize != 0 {
                if SetWindowSubclass(window, Some(extend_client_top), 0, 0) == 0 {
                    return false;
                }
                SetWindowLongPtrW(window, GWL_STYLE, style & !(WS_CAPTION as isize));
                SetWindowPos(
                    window,
                    std::ptr::null_mut(),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED,
                );
            }
        }
        return true;
    }
    #[cfg(not(windows))]
    {
        true
    }
    #[cfg(windows)]
    {
        false
    }
}

#[cfg(windows)]
unsafe extern "system" fn extend_client_top(
    window: windows_sys::Win32::Foundation::HWND,
    message: u32,
    wparam: windows_sys::Win32::Foundation::WPARAM,
    lparam: windows_sys::Win32::Foundation::LPARAM,
    id: usize,
    _: usize,
) -> windows_sys::Win32::Foundation::LRESULT {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
    use windows_sys::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        HTCLIENT, HTLEFT, HTRIGHT, HTTOP, HTTOPLEFT, HTTOPRIGHT, IsZoomed, SM_CXPADDEDBORDER,
        SM_CYSIZEFRAME, WM_NCCALCSIZE, WM_NCDESTROY, WM_NCHITTEST,
    };

    // SAFETY: NCCALCSIZE 的 LPARAM 指向 RECT，或者首字段为 RECT 的 NCCALCSIZE_PARAMS。
    unsafe {
        if message == WM_NCCALCSIZE && lparam != 0 && IsZoomed(window) == 0 {
            let client = lparam as *mut RECT;
            let top = (*client).top;
            DefSubclassProc(window, message, wparam, lparam);
            // 保留系统计算的三边尺寸，只把自绘标题栏延伸到窗口顶部。
            (*client).top = top;
            return 0;
        }
        if message == WM_NCDESTROY {
            RemoveWindowSubclass(window, Some(extend_client_top), id);
        }
        let result = DefSubclassProc(window, message, wparam, lparam);
        if message == WM_NCHITTEST && IsZoomed(window) == 0 {
            // 标题栏延伸后，顶边由客户区绘制，但仍要响应系统的拖拽缩放。
            let y = (lparam >> 16) as i16 as i32;
            let (_, top, _, _) = rect(window);
            let dpi = GetDpiForWindow(window);
            let height = GetSystemMetricsForDpi(SM_CYSIZEFRAME, dpi)
                + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi);
            if (top..top + height).contains(&y) {
                return match result as u32 {
                    HTCLIENT => HTTOP as isize,
                    HTLEFT => HTTOPLEFT as isize,
                    HTRIGHT => HTTOPRIGHT as isize,
                    _ => result,
                };
            }
        }
        result
    }
}

/// 窗口当前是否处于最大化状态。
pub fn is_maximized() -> bool {
    #[cfg(windows)]
    if let Some(window) = main_window() {
        // SAFETY: 窗口句柄有效，这个函数只查询状态。
        return unsafe { windows_sys::Win32::UI::WindowsAndMessaging::IsZoomed(window) != 0 };
    }
    false
}

/// 最小化窗口。成功时返回 `true`。
pub fn minimize() -> bool {
    #[cfg(windows)]
    return show(windows_sys::Win32::UI::WindowsAndMessaging::SW_MINIMIZE);
    #[cfg(not(windows))]
    false
}

/// 在最大化和还原之间切换。成功时返回 `true`。
pub fn toggle_maximize() -> bool {
    #[cfg(windows)]
    return show(if is_maximized() {
        windows_sys::Win32::UI::WindowsAndMessaging::SW_RESTORE
    } else {
        windows_sys::Win32::UI::WindowsAndMessaging::SW_MAXIMIZE
    });
    #[cfg(not(windows))]
    false
}

/// 最大化后的窗口不要盖住任务栏。
///
/// 没有系统标题栏的窗口被最大化时（点击最大化按钮，或者把窗口拖到屏幕顶边），
/// 系统会让他占满整个屏幕。这里把这样的窗口收回到任务栏之外的工作区。
pub fn keep_maximized_on_work_area() {
    #[cfg(windows)]
    if let (Some(window), true) = (main_window(), is_maximized()) {
        let Some(work) = work_area(window) else {
            return;
        };
        let current = rect(window);
        if current != work {
            // SAFETY: 窗口句柄有效，其余参数是普通数值。
            unsafe {
                windows_sys::Win32::UI::WindowsAndMessaging::SetWindowPos(
                    window,
                    std::ptr::null_mut(),
                    work.0,
                    work.1,
                    work.2 - work.0,
                    work.3 - work.1,
                    windows_sys::Win32::UI::WindowsAndMessaging::SWP_NOZORDER,
                );
            }
        }
    }
}

#[cfg(windows)]
fn show(command: windows_sys::Win32::UI::WindowsAndMessaging::SHOW_WINDOW_CMD) -> bool {
    match main_window() {
        Some(window) => {
            // SAFETY: 窗口句柄有效，`command` 是系统定义的显示方式。
            unsafe { windows_sys::Win32::UI::WindowsAndMessaging::ShowWindow(window, command) };
            true
        }
        None => false,
    }
}

/// 窗口所在显示器上任务栏之外的区域：(左, 上, 右, 下)。
#[cfg(windows)]
fn work_area(window: windows_sys::Win32::Foundation::HWND) -> Option<(i32, i32, i32, i32)> {
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
    };
    // SAFETY: 结构体已按系统要求清零并填入自身大小，窗口句柄有效。
    unsafe {
        let monitor = MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..std::mem::zeroed()
        };
        if GetMonitorInfoW(monitor, &mut info) == 0 {
            return None;
        }
        Some((
            info.rcWork.left,
            info.rcWork.top,
            info.rcWork.right,
            info.rcWork.bottom,
        ))
    }
}

#[cfg(windows)]
fn rect(window: windows_sys::Win32::Foundation::HWND) -> (i32, i32, i32, i32) {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowRect;
    // SAFETY: 传入的是有效的矩形指针和窗口句柄。
    unsafe {
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        GetWindowRect(window, &mut rect);
        (rect.left, rect.top, rect.right, rect.bottom)
    }
}

/// 找到本进程的主窗口（本工具只有一个），找到后记住它的句柄。
#[cfg(windows)]
fn main_window() -> Option<windows_sys::Win32::Foundation::HWND> {
    use finder::{FOUND, SEARCH};
    use windows_sys::Win32::System::Threading::GetCurrentProcessId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{EnumWindows, IsWindow};

    FOUND.with(|found| {
        if let Some(window) = found.get() {
            // SAFETY: 只检查句柄是否仍然有效。
            if unsafe { IsWindow(window) } != 0 {
                return Some(window);
            }
        }
        // SAFETY: 取得当前进程的编号不涉及内存安全；回调满足系统要求的签名，并且不跨越线程访问数据。
        unsafe {
            SEARCH.with(|search| search.set((GetCurrentProcessId(), None, 0)));
            EnumWindows(Some(finder::visit), 0);
        }
        // 输入法等组件也会在本进程里创建小窗口，主窗口是其中面积最大的那个。
        // cpui 在绘制第一帧后才显示主窗口，窗口边框要在这之前设置。
        let window = SEARCH.with(|search| {
            let (_, window, area) = search.get();
            if area > 100 * 100 { window } else { None }
        });
        found.set(window);
        window
    })
}

#[cfg(windows)]
mod finder {
    use std::cell::Cell;
    use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;

    thread_local! {
        /// 已经找到的主窗口。
        pub(super) static FOUND: Cell<Option<HWND>> = const { Cell::new(None) };
        /// 一次查找过程中：本进程的编号、目前面积最大的窗口及其面积。
        pub(super) static SEARCH: Cell<(u32, Option<HWND>, i64)> = const { Cell::new((0, None, 0)) };
    }

    pub(super) unsafe extern "system" fn visit(window: HWND, _: LPARAM) -> BOOL {
        SEARCH.with(|search| {
            // SAFETY: 回调只读写本线程的 thread-local 变量，并调用接受任意窗口句柄的系统函数。
            unsafe {
                let mut process = 0u32;
                GetWindowThreadProcessId(window, &mut process);
                if process == search.get().0 {
                    let (left, top, right, bottom) = super::rect(window);
                    let area = i64::from(right - left) * i64::from(bottom - top);
                    if area > search.get().2 {
                        search.set((process, Some(window), area));
                    }
                }
            }
            1
        })
    }
}
