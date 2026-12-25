pub(crate) use crate::host_document::read_selection_full as read_selection_for_validation;
use crate::host_document::InputPosition;
use openless_desktop_host::selection::{direct_delivery, target_position};
use std::time::Duration;

#[derive(Debug, Clone, Default)]
pub(crate) struct SelectionInsertionTarget {
    pub(crate) cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    dictation_position: InputPosition,
    pub(crate) original_clipboard: std::sync::Arc<parking_lot::Mutex<Option<u64>>>,
    dictation_control: Option<Vec<i32>>,
    windows: Option<WindowsSelectionTarget>,
    windows_app: Option<openless_core::app_style_routing::InputApp>,
    pub(crate) wecom_web: bool,
    pub(crate) codex_desktop: bool,
    captured_via_clipboard: bool,
    read_only_target: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WindowsSelectionTarget {
    foreground_window: usize,
    focused_window: usize,
    foreground_process_id: u32,
    foreground_thread_id: u32,
    focused_process_id: u32,
    focused_thread_id: u32,
}

impl SelectionInsertionTarget {
    fn is_native_bound(&self) -> bool {
        !self.captured_via_clipboard
            && self.dictation_control.is_some()
            && self.dictation_position.exact().is_some()
    }

    pub(crate) fn allows_document_readback(&self) -> bool {
        !self.wecom_web && self.dictation_position != InputPosition::Unverified
    }

    pub(crate) fn ime_submit_target(&self) -> Option<crate::windows_ime_ipc::ImeSubmitTarget> {
        use crate::windows_ime_ipc::ImeSubmitTarget;

        let target = self.windows?;
        [
            ImeSubmitTarget {
                process_id: target.focused_process_id,
                thread_id: target.focused_thread_id,
                window_handle: target.focused_window,
            },
            ImeSubmitTarget {
                process_id: target.foreground_process_id,
                thread_id: target.foreground_thread_id,
                window_handle: target.foreground_window,
            },
        ]
        .into_iter()
        .find(|id| id.process_id != 0 && id.thread_id != 0 && id.window_handle != 0)
    }
}

/// Keep the recording context intact while sharing one delivery destination
/// across the initial commit, TSF recovery, and any later cancellation.
pub(crate) struct DictationTarget {
    original: SelectionInsertionTarget,
    at_delivery: std::sync::OnceLock<SelectionInsertionTarget>,
}

impl DictationTarget {
    pub(crate) fn new(original: SelectionInsertionTarget) -> Self {
        Self {
            original,
            at_delivery: Default::default(),
        }
    }

    pub(crate) fn active(&self) -> &SelectionInsertionTarget {
        self.at_delivery.get().unwrap_or(&self.original)
    }

    pub(crate) fn for_delivery(
        &self,
        insert_at_current_cursor: bool,
        capture: impl FnOnce() -> SelectionInsertionTarget,
    ) -> &SelectionInsertionTarget {
        if !insert_at_current_cursor {
            return &self.original;
        }
        self.at_delivery.get_or_init(|| {
            // A missing foreground window is also a result. Never reuse the old HWND.
            let mut current = capture();
            current.cancelled = self.original.cancelled.clone();
            current
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SelectionInsertionTargetValidation {
    Valid,
    TargetUnavailable,
    TargetChanged,
    SelectionChanged,
}

impl SelectionInsertionTargetValidation {
    pub(crate) const fn error_code(self) -> Option<&'static str> {
        match self {
            Self::Valid => None,
            Self::TargetUnavailable => Some("selectionPolishTargetUnavailable"),
            Self::TargetChanged => Some("selectionPolishTargetChanged"),
            Self::SelectionChanged => Some("selectionPolishSelectionChanged"),
        }
    }
}

fn capture_window_target() -> SelectionInsertionTarget {
    use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

    let foreground = unsafe { GetForegroundWindow() };
    let windows = capture_windows_selection_target_for_window(foreground);
    let windows_app = windows.map_or_else(
        || windows_app_for_window(foreground),
        |target| crate::activity_app_icons::app_for_pid(target.focused_process_id),
    );
    SelectionInsertionTarget {
        windows,
        codex_desktop: windows_app.as_ref().is_some_and(|app| is_codex_desktop(&app.path)),
        windows_app: windows_app.map(|app| app.input),
        ..Default::default()
    }
}

fn capture_control(mut target: SelectionInsertionTarget) -> SelectionInsertionTarget {
    target.read_only_target = crate::host_document::focused_is_password_or_readonly().1;
    target.dictation_control = crate::host_document::focused_input_identity();
    target.dictation_position = crate::host_document::capture_input_position();
    target
}

pub(crate) fn capture_selection_insertion_target() -> SelectionInsertionTarget {
    capture_control(capture_window_target())
}

fn is_wecom_web(focused: Option<&str>, foreground: Option<&str>) -> bool {
    // app_for_pid returns the executable stem. WXWork itself also hosts native chats.
    [focused, foreground]
        .into_iter()
        .flatten()
        .any(|name| name.eq_ignore_ascii_case("WXWorkWeb"))
}

fn is_codex_desktop(path: &std::path::Path) -> bool {
    let Some(exe) = path.file_name() else {
        return false;
    };
    // The packaged Codex editor can use ChatGPT.exe. Match its package as
    // well so an independent ChatGPT installation keeps its normal policy.
    const PACKAGE: &str = "OpenAI.Codex_";
    exe.eq_ignore_ascii_case("Codex.exe")
        || (exe.eq_ignore_ascii_case("ChatGPT.exe")
            && path.ancestors().skip(1).take(2).any(|dir| {
                dir.file_name()
                    .and_then(|name| name.to_str())
                    .and_then(|name| name.get(..PACKAGE.len()))
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case(PACKAGE))
            }))
}

pub(crate) fn capture_dictation_window() -> SelectionInsertionTarget {
    let mut target = capture_window_target();
    let foreground = target
        .windows
        .filter(|window| window.foreground_process_id != window.focused_process_id)
        .and_then(|window| crate::activity_app_icons::app_for_pid(window.foreground_process_id));
    target.wecom_web = is_wecom_web(
        target.windows_app.as_ref().map(|app| app.name.as_str()),
        foreground.as_ref().map(|app| app.input.name.as_str()),
    );
    target.codex_desktop |= foreground.as_ref().is_some_and(|app| is_codex_desktop(&app.path));
    target
}

pub(crate) fn capture_dictation_insertion_target() -> SelectionInsertionTarget {
    let target = capture_dictation_window();
    // A synchronous UIA query can block the embedded editor and its WXWork parent.
    // Keep the exact Win32 window, thread and process identities for guarded paste.
    if target.wecom_web {
        target
    } else {
        capture_control(target)
    }
}

pub(crate) fn capture_selection_text(
    target: &mut SelectionInsertionTarget,
) -> Result<Option<String>, openless_core::BackendError> {
    let (is_password, is_read_only) = crate::host_document::focused_is_password_or_readonly();
    target.read_only_target = is_read_only;
    if is_password {
        return Err(openless_core::BackendError::new(
            openless_core::BackendErrorCode::InvalidArgument,
            "selectionPolishSecureInputBlocked",
        ));
    }

    if let Some(text) = read_selection_for_validation() {
        if !text.is_empty() {
            return Ok(Some(text));
        }
    }

    // If UIA/Win32 explicitly reported a 0-length caret, avoid sending Ctrl+C
    // (editors like VS Code copy the whole current line when nothing is selected).
    if !can_clipboard_capture_selection(target) {
        return Ok(None);
    }

    if !window_target_is_current(target) {
        return Err(openless_core::BackendError::new(
            openless_core::BackendErrorCode::Cancelled,
            "selectionPolishTargetChanged",
        ));
    }

    match crate::insertion::capture_selection_via_clipboard() {
        Ok(Some(text)) if !text.is_empty() => {
            target.captured_via_clipboard = true;
            Ok(Some(text))
        }
        Ok(_) => Ok(None),
        Err(error) => {
            log::warn!("[selection] Windows clipboard selection capture failed: {error}");
            Ok(None)
        }
    }
}

pub(crate) fn protect_selection_original(
    target: &SelectionInsertionTarget,
    text: &str,
) -> Result<(), String> {
    if target.cancelled.load(std::sync::atomic::Ordering::Acquire) {
        return Err("selection session cancelled".into());
    }
    let revision = crate::insertion::copy_text_to_clipboard_guarded(text, || {
        !target.cancelled.load(std::sync::atomic::Ordering::Acquire)
    })?;
    *target.original_clipboard.lock() = revision;
    if target.original_clipboard.lock().is_none() {
        return Err("selectionOriginalCopyFailed".into());
    }
    Ok(())
}

pub(crate) fn selection_result_fallback(
    target: &SelectionInsertionTarget,
    text: &str,
) -> Result<openless_core::InsertOutcome, openless_core::BackendError> {
    if target.cancelled.load(std::sync::atomic::Ordering::Acquire) {
        return Err(openless_core::BackendError::new(
            openless_core::BackendErrorCode::Cancelled,
            "selection session cancelled",
        ));
    }
    let expected = *target.original_clipboard.lock();
    if crate::insertion::copy_text_to_clipboard_if_current(text, expected, || {
        !target.cancelled.load(std::sync::atomic::Ordering::Acquire)
    })
    .map_err(|error| {
        openless_core::BackendError::new(openless_core::BackendErrorCode::Platform, error)
    })? {
        Ok(openless_core::InsertOutcome::CopiedFallback)
    } else {
        Err(openless_core::BackendError::new(
            openless_core::BackendErrorCode::InvalidState,
            "selectionResultInHistory",
        )
        .target_unavailable())
    }
}

fn map_selection_paste_status(
    status: crate::types::InsertStatus,
    fallback: impl FnOnce() -> Result<openless_core::InsertOutcome, openless_core::BackendError>,
) -> Result<openless_core::InsertOutcome, openless_core::BackendError> {
    match status {
        crate::types::InsertStatus::Inserted => Ok(openless_core::InsertOutcome::Inserted),
        crate::types::InsertStatus::PasteSent => Ok(openless_core::InsertOutcome::PasteSent),
        crate::types::InsertStatus::CopiedFallback => {
            Ok(openless_core::InsertOutcome::CopiedFallback)
        }
        crate::types::InsertStatus::Failed | crate::types::InsertStatus::NotRequested => fallback(),
    }
}

pub(crate) fn insert_selection_result(
    target: &SelectionInsertionTarget,
    source_text: &str,
    text: &str,
) -> Result<openless_core::InsertOutcome, openless_core::BackendError> {
    if target.read_only_target || target.dictation_position == InputPosition::Unverified {
        return selection_result_fallback(target, text);
    }

    if !target.is_native_bound() {
        let expected = *target.original_clipboard.lock();
        let status = crate::insertion::TextInserter::new().insert_guarded(
            text,
            false,
            crate::types::PasteShortcut::CtrlV,
            expected,
            || non_native_paste_is_current(target),
        );
        return map_selection_paste_status(status, || selection_result_fallback(target, text));
    }

    direct_delivery::deliver(
        || {
            let _delivery = crate::insertion::clipboard_delivery::lock();
            direct_delivery::native_result(crate::host_document::replace_selection_direct(
                source_text,
                text,
                || selection_insertion_target_is_current(target),
                target,
            ))
        },
        |error| {
            if error.code == openless_core::BackendErrorCode::OutcomeUnknown {
                return direct_delivery::fallback_result(
                    error,
                    selection_result_fallback(target, text),
                );
            }
            let expected = *target.original_clipboard.lock();
            let status = crate::insertion::TextInserter::new().insert_guarded(
                text,
                false,
                crate::types::PasteShortcut::CtrlV,
                expected,
                || selection_insertion_target_is_current(target),
            );
            map_selection_paste_status(status, || selection_result_fallback(target, text))
        },
    )
}

fn opaque_target_token(domain: &str, value: impl std::hash::Hash) -> String {
    use std::hash::{Hash, Hasher};
    static SALT: std::sync::OnceLock<uuid::Uuid> = std::sync::OnceLock::new();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    SALT.get_or_init(uuid::Uuid::new_v4).hash(&mut hasher);
    domain.hash(&mut hasher);
    value.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

pub(crate) fn target_identity(
    target: &SelectionInsertionTarget,
) -> Option<openless_core::host_document::target::HostTargetIdentity> {
    use openless_core::host_document::target::{
        HostSelectionRange, HostTargetIdentity, HostTextUnit,
    };
    {
        let captured = target.windows.as_ref()?;
        Some(HostTargetIdentity {
            process_id: captured.focused_process_id,
            window_token: opaque_target_token("window", captured.foreground_window),
            control_token: opaque_target_token("control", target.dictation_control.as_ref()?),
            selection: target
                .dictation_position
                .exact()
                .map(|(start, length)| HostSelectionRange {
                    start,
                    length,
                    unit: HostTextUnit::Native,
                }),
        })
    }
}

pub(crate) fn validate_target(
    target: &SelectionInsertionTarget,
) -> openless_core::host_document::target::HostTargetValidation {
    use openless_core::host_document::target::HostTargetValidation as Validation;
    if target.cancelled.load(std::sync::atomic::Ordering::Acquire) {
        return Validation::Cancelled;
    }
    if target_identity(target).is_none() {
        return Validation::Unavailable;
    }
    if !native_input_target_is_current(target) {
        return Validation::TargetChanged;
    }
    {
        let Some(captured) = target.dictation_position.exact() else {
            return Validation::Unavailable;
        };
        let Some(current) = crate::host_document::focused_input_position() else {
            return Validation::Unavailable;
        };
        if !target_position::unchanged(Some(captured), Some(current)) {
            return Validation::PositionChanged;
        }
    }
    if native_input_target_is_current(target) {
        Validation::Current
    } else {
        Validation::TargetChanged
    }
}

pub(crate) fn selection_insertion_target_is_captured(target: &SelectionInsertionTarget) -> bool {
    {
        target.windows.is_some()
    }
}

pub(crate) fn dictation_destination_is_current(target: &SelectionInsertionTarget) -> bool {
    if selection_insertion_target_is_cancelled(target) {
        return false;
    }
    if target.dictation_control.is_some() {
        native_input_target_is_current(target)
    } else {
        target.windows.is_some() && target.windows == capture_windows_selection_target()
    }
}

fn window_target_is_current(target: &SelectionInsertionTarget) -> bool {
    if target.cancelled.load(std::sync::atomic::Ordering::Acquire) {
        return false;
    }
    target.windows.is_some_and(|captured| {
        capture_windows_selection_target().is_some_and(|current| {
            current.foreground_window == captured.foreground_window
                && current.foreground_process_id == captured.foreground_process_id
        })
    })
}

pub(crate) fn capture_is_current(target: &SelectionInsertionTarget) -> bool {
    if target.dictation_position == InputPosition::Unverified {
        // Native selection text can still be read, but automatic replacement
        // cannot be tied to one occurrence in the document.
        return native_input_target_is_current(target);
    }
    if target.is_native_bound() {
        native_input_target_is_current(target)
            && target
                .dictation_position
                .exact()
                .is_none_or(|position| crate::host_document::focused_input_position() == Some(position))
    } else {
        window_target_is_current(target)
    }
}

pub(crate) fn verified_caret(target: &SelectionInsertionTarget) -> bool {
    let captured = target.dictation_position.exact();
    captured.is_some_and(|(_, length)| length == 0) && selection_insertion_target_is_current(target)
}

pub(crate) fn selection_insertion_target_is_current(target: &SelectionInsertionTarget) -> bool {
    if target.cancelled.load(std::sync::atomic::Ordering::Acquire)
        || target.dictation_position.exact().is_none()
        || target.dictation_control.is_none()
        || target.windows.is_none()
        || target.windows != capture_windows_selection_target()
    {
        return false;
    }
    if !target_position::unchanged(
        target.dictation_position.exact(),
        crate::host_document::focused_input_position(),
    ) {
        return false;
    }
    native_input_target_is_current(target)
}

pub(crate) fn selection_write_identity_is_current(target: &SelectionInsertionTarget) -> bool {
    native_input_target_is_current(target)
}

// A successful insertion moves the caret. Observe only the same focused child
// and UIA control, without scanning back to the document start on each check.
pub(crate) fn observation_target_identity_if_current(
    target: &SelectionInsertionTarget,
) -> Option<&[i32]> {
    observation_identity(target, capture_windows_selection_target)
}

fn observation_identity(
    target: &SelectionInsertionTarget,
    window: impl FnOnce() -> Option<WindowsSelectionTarget>,
) -> Option<&[i32]> {
    let control = target.dictation_control.as_deref()?;
    if control.is_empty()
        || !target.is_native_bound()
        || !target.allows_document_readback()
        || selection_insertion_target_is_cancelled(target)
        || target.windows? != window()?
    {
        return None;
    }
    Some(control)
}

pub(crate) fn selection_insertion_target_is_cancelled(target: &SelectionInsertionTarget) -> bool {
    target.cancelled.load(std::sync::atomic::Ordering::Acquire)
}

pub(crate) fn material_insertion_target_is_current(target: &SelectionInsertionTarget) -> bool {
    if !target.allows_document_readback() {
        // Without a UIA caret, require the same focused child for every part.
        return dictation_destination_is_current(target);
    }
    if selection_insertion_target_is_cancelled(target) {
        return false;
    }
    {
        return target.windows.is_some_and(|captured| {
            capture_windows_selection_target()
                .is_some_and(|current| current.foreground_window == captured.foreground_window)
        });
    }
}

fn native_input_target_is_current(target: &SelectionInsertionTarget) -> bool {
    if target.cancelled.load(std::sync::atomic::Ordering::Acquire) {
        return false;
    }
    {
        let Some(captured) = target.windows else {
            return false;
        };
        return capture_windows_selection_target().as_ref() == Some(&captured)
            && target_position::same_control(
                target.dictation_control.as_deref(),
                crate::host_document::focused_input_identity().as_deref(),
            );
    }
}

fn windows_terminal_app(app: Option<&openless_core::app_style_routing::InputApp>) -> bool {
    const TERMINAL_NAMES: &[&str] = &[
        "windowsterminal",
        "wt",
        "cmd",
        "powershell",
        "pwsh",
        "conhost",
        "mintty",
        "alacritty",
        "wezterm",
        "wezterm-gui",
        "kitty",
        "hyper",
        "tabby",
    ];
    app.is_some_and(|app| {
        let lower = app.name.trim().to_ascii_lowercase();
        TERMINAL_NAMES.iter().any(|name| lower == *name)
    })
}

fn can_clipboard_capture_selection(target: &SelectionInsertionTarget) -> bool {
    !matches!(
        target.dictation_position,
        InputPosition::Exact(_, 0) | InputPosition::Unverified
    ) && !windows_terminal_app(target.windows_app.as_ref())
}

fn non_native_destination_matches(
    captured: WindowsSelectionTarget,
    current: WindowsSelectionTarget,
    captured_control: Option<&[i32]>,
    current_control: Option<&[i32]>,
    captured_pos: Option<(u64, u64)>,
    current_pos: Option<(u64, u64)>,
) -> bool {
    if !windows_selection_targets_match(captured, current) {
        return false;
    }
    if captured_control.is_some() && !target_position::same_control(captured_control, current_control)
    {
        return false;
    }
    if captured_pos.is_some() && !target_position::unchanged(captured_pos, current_pos) {
        return false;
    }
    true
}

fn non_native_paste_is_current(target: &SelectionInsertionTarget) -> bool {
    if target.cancelled.load(std::sync::atomic::Ordering::Acquire)
        || target.read_only_target
        || target.dictation_position == InputPosition::Unverified
        || windows_terminal_app(target.windows_app.as_ref())
    {
        return false;
    }
    let Some(captured) = target.windows else {
        return false;
    };
    let Some(current) = capture_windows_selection_target() else {
        return false;
    };
    let current_control = target
        .dictation_control
        .as_ref()
        .and_then(|_| crate::host_document::focused_input_identity());
    let current_pos = target
        .dictation_position
        .exact()
        .and_then(|_| crate::host_document::focused_input_position());
    if !non_native_destination_matches(
        captured,
        current,
        target.dictation_control.as_deref(),
        current_control.as_deref(),
        target.dictation_position.exact(),
        current_pos,
    ) {
        return false;
    }
    let (is_password, is_read_only) = crate::host_document::focused_is_password_or_readonly();
    !is_password && !is_read_only
}

pub(crate) fn validate_selection_insertion_target(
    target: &SelectionInsertionTarget,
    expected_selection: &str,
) -> SelectionInsertionTargetValidation {
    use openless_desktop_host::selection::non_native::{self, NonNativeOutcome};

    if target.cancelled.load(std::sync::atomic::Ordering::Acquire) {
        return SelectionInsertionTargetValidation::TargetChanged;
    }
    if target.dictation_position == InputPosition::Unverified {
        return SelectionInsertionTargetValidation::TargetUnavailable;
    }
    let Some(captured) = target.windows else {
        return SelectionInsertionTargetValidation::TargetUnavailable;
    };

    if !target.is_native_bound() {
        return match non_native::revalidate(
            expected_selection,
            target.captured_via_clipboard,
            &target.original_clipboard,
            || non_native_paste_is_current(target),
            read_selection_for_validation,
            crate::insertion::clipboard_sequence,
            crate::insertion::capture_selection_via_clipboard_with_receipt,
        ) {
            NonNativeOutcome::Valid => SelectionInsertionTargetValidation::Valid,
            NonNativeOutcome::TargetChanged => SelectionInsertionTargetValidation::TargetChanged,
            NonNativeOutcome::SelectionChanged => {
                SelectionInsertionTargetValidation::SelectionChanged
            }
        };
    }

    if !selection_insertion_target_is_current(target) {
        return SelectionInsertionTargetValidation::TargetChanged;
    }
    let Some(current_before_copy) = capture_windows_selection_target() else {
        return SelectionInsertionTargetValidation::TargetUnavailable;
    };
    if !windows_selection_targets_match(captured, current_before_copy) {
        return SelectionInsertionTargetValidation::TargetChanged;
    }

    let current_selection = crate::host_document::read_selection_full();
    if !selection_text_matches(expected_selection, current_selection.as_deref()) {
        return SelectionInsertionTargetValidation::SelectionChanged;
    }

    let Some(current_after_copy) = capture_windows_selection_target() else {
        return SelectionInsertionTargetValidation::TargetUnavailable;
    };
    if !windows_selection_targets_match(captured, current_after_copy) {
        return SelectionInsertionTargetValidation::TargetChanged;
    }
    if !selection_insertion_target_is_current(target) {
        return SelectionInsertionTargetValidation::TargetChanged;
    }
    SelectionInsertionTargetValidation::Valid
}

pub(crate) fn reactivate_selection_insertion_target(target: &SelectionInsertionTarget) -> bool {
    reactivate_insertion_target(target, target.is_native_bound())
}

pub(crate) fn reactivate_dictation_insertion_target(target: &SelectionInsertionTarget) -> bool {
    reactivate_insertion_target(target, false)
}

fn windows_target_matches_for_reactivation(
    captured_window: usize,
    captured_pid: u32,
    current_window: usize,
    current_pid: u32,
    exact_match: bool,
    strict_control: bool,
) -> bool {
    if strict_control {
        exact_match
    } else {
        current_window == captured_window && current_pid == captured_pid
    }
}

fn reactivate_insertion_target(target: &SelectionInsertionTarget, strict_control: bool) -> bool {
    {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{
            BringWindowToTop, IsIconic, SetForegroundWindow, ShowWindow, SW_RESTORE,
        };

        let Some(captured) = target.windows else {
            return false;
        };
        if capture_windows_selection_target().is_some_and(|current| {
            windows_target_matches_for_reactivation(
                captured.foreground_window,
                captured.foreground_process_id,
                current.foreground_window,
                current.foreground_process_id,
                current == captured,
                strict_control,
            )
        }) {
            return true;
        }
        if captured.foreground_process_id == std::process::id() {
            return false;
        }
        unsafe {
            let foreground = HWND(captured.foreground_window as *mut _);
            if IsIconic(foreground).as_bool() {
                let _ = ShowWindow(foreground, SW_RESTORE);
            }
            let _ = BringWindowToTop(foreground);
            let _ = SetForegroundWindow(foreground);
        }
        std::thread::sleep(Duration::from_millis(80));
        if !strict_control
            && capture_windows_selection_target().is_some_and(|current| {
                current.foreground_window == captured.foreground_window
                    && current.foreground_process_id == captured.foreground_process_id
            })
        {
            return true;
        }
        return capture_windows_selection_target().as_ref() == Some(&captured);
    }
}

pub(crate) fn capture_explicit_qa_selection() -> Option<openless_core::SelectionCapture> {
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(GetForegroundWindow(), Some(&mut pid)) };
    if pid == 0 || pid == std::process::id() {
        return None;
    }
    let text = crate::host_document::read_qa_selection();
    text.filter(|text| !text.trim().is_empty())
        .map(|text| openless_core::SelectionCapture {
            text,
            source_app: current_front_app(),
        })
}

fn selection_text_matches(expected: &str, actual: Option<&str>) -> bool {
    actual.is_some_and(|actual| actual == expected)
}

fn capture_windows_selection_target() -> Option<WindowsSelectionTarget> {
    use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
    capture_windows_selection_target_for_window(unsafe { GetForegroundWindow() })
}

fn capture_windows_selection_target_for_window(
    foreground: windows::Win32::Foundation::HWND,
) -> Option<WindowsSelectionTarget> {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetGUIThreadInfo, GetWindowThreadProcessId, GUITHREADINFO,
    };

    unsafe {
        if foreground.0.is_null() {
            return None;
        }

        let mut foreground_process_id = 0;
        let foreground_thread_id =
            GetWindowThreadProcessId(foreground, Some(&mut foreground_process_id));
        if foreground_process_id == 0 || foreground_thread_id == 0 {
            return None;
        }

        let mut gui_info = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        let focused = if GetGUIThreadInfo(foreground_thread_id, &mut gui_info).is_ok()
            && !gui_info.hwndFocus.0.is_null()
        {
            gui_info.hwndFocus
        } else {
            foreground
        };
        let mut focused_process_id = 0;
        let focused_thread_id = GetWindowThreadProcessId(focused, Some(&mut focused_process_id));
        if focused_process_id == 0 || focused_thread_id == 0 {
            return None;
        }

        Some(WindowsSelectionTarget {
            foreground_window: foreground.0 as usize,
            focused_window: focused.0 as usize,
            foreground_process_id,
            foreground_thread_id,
            focused_process_id,
            focused_thread_id,
        })
    }
}

fn windows_selection_targets_match(
    captured: WindowsSelectionTarget,
    current: WindowsSelectionTarget,
) -> bool {
    captured == current
}

pub(crate) fn front_app_for_target(target: &SelectionInsertionTarget) -> Option<String> {
    target.windows_app.as_ref().map(|app| app.name.clone())
}

pub(crate) fn input_app_for_target(
    target: &SelectionInsertionTarget,
) -> Option<openless_core::app_style_routing::InputApp> {
    {
        let captured = target.windows?;
        if captured.focused_process_id == std::process::id() {
            return None;
        }
        target.windows_app.clone()
    }
}

pub(crate) fn ime_target_for_selection(
    target: &SelectionInsertionTarget,
) -> Option<crate::windows_ime_ipc::ImeSubmitTarget> {
    let captured = target.windows?;
    Some(crate::windows_ime_ipc::ImeSubmitTarget {
        process_id: captured.focused_process_id,
        thread_id: captured.focused_thread_id,
        window_handle: captured.focused_window,
    })
}

fn windows_app_for_window(
    hwnd: windows::Win32::Foundation::HWND,
) -> Option<crate::activity_app_icons::WindowsApp> {
    use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;

    if hwnd.0.is_null() {
        return None;
    }
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    crate::activity_app_icons::app_for_pid(pid)
}

pub(crate) fn current_front_app_parts() -> (Option<String>, Option<String>) {
    use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
    (
        windows_app_for_window(unsafe { GetForegroundWindow() }).map(|app| app.input.name),
        None,
    )
}

pub(crate) fn current_front_app() -> Option<String> {
    match current_front_app_parts() {
        (Some(name), Some(bundle)) => Some(format!("{name} ({bundle})")),
        (Some(name), None) => Some(name),
        (None, Some(bundle)) => Some(bundle),
        (None, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_desktop_recognizes_its_package_without_matching_other_chat_clients() {
        use std::path::Path;
        assert!(is_codex_desktop(Path::new(
            r"C:\Program Files\WindowsApps\OpenAI.Codex_1.0.0.0_x64__test\app\ChatGPT.exe"
        )));
        assert!(is_codex_desktop(Path::new(r"C:\Apps\Codex\CODEX.exe")));
        for other in [
            r"C:\Apps\ChatGPT.exe",
            r"C:\WindowsApps\OpenAI.ChatGPT_1.0.0.0_x64__test\app\ChatGPT.exe",
            r"C:\WindowsApps\OpenAI.Codex_1.0.0.0_x64__test\app\helper.exe",
            r"C:\Apps\CodexHelper.exe",
            r"C:\Apps\Code.exe",
        ] {
            assert!(!is_codex_desktop(Path::new(other)), "{other}");
        }
    }

    #[test]
    fn wecom_web_is_identified_by_the_editor_process_on_either_side_of_focus() {
        assert!(is_wecom_web(Some("WXWorkWeb"), Some("WXWork")));
        assert!(is_wecom_web(Some("renderer"), Some("wxworkweb")));
        assert!(is_wecom_web(Some("WXWORKWEB"), None));
        assert!(!is_wecom_web(Some("WXWork"), None));
        assert!(!is_wecom_web(Some("WXWorkWebHelper"), Some("WXWork")));
        assert!(!is_wecom_web(Some("chrome"), Some("msedge")));
        assert!(!is_wecom_web(None, None));
    }

    #[test]
    fn wecom_web_window_binding_cannot_authorize_document_reads() {
        let target = SelectionInsertionTarget {
            windows: Some(windows_target(10)),
            wecom_web: true,
            ..Default::default()
        };
        assert!(selection_insertion_target_is_captured(&target));
        assert!(!selection_insertion_target_is_current(&target));
        assert_eq!(target_identity(&target), None);
        assert!(!verified_caret(&target));
        assert!(observation_target_identity_if_current(&target).is_none());
    }

    #[test]
    fn unverified_range_cannot_trigger_copy_or_automatic_replacement() {
        let mut target = SelectionInsertionTarget {
            windows: Some(windows_target(10)),
            dictation_control: Some(vec![1, 2]),
            dictation_position: InputPosition::Unverified,
            ..Default::default()
        };
        assert!(!can_clipboard_capture_selection(&target));
        assert!(!non_native_paste_is_current(&target));
        assert!(!verified_caret(&target));
        assert!(!target.allows_document_readback());
        assert!(observation_identity(&target, || unreachable!()).is_none());
        assert_eq!(
            validate_selection_insertion_target(&target, "repeated text"),
            SelectionInsertionTargetValidation::TargetUnavailable
        );
        target.dictation_position = InputPosition::Exact(4, 0);
        assert!(!can_clipboard_capture_selection(&target));
        target.dictation_position = InputPosition::Unavailable;
        assert!(can_clipboard_capture_selection(&target));
    }

    #[test]
    fn observation_binds_the_control_independently_of_pre_insert_position() {
        let original = windows_target(10);
        let mut target = SelectionInsertionTarget {
            windows: Some(original),
            dictation_control: Some(vec![1, 2]),
            dictation_position: InputPosition::Exact(4, 0),
            ..Default::default()
        };
        assert_eq!(
            observation_identity(&target, || Some(original)),
            Some(&[1, 2][..])
        );
        let mut sibling = original;
        sibling.focused_window += 1;
        assert!(observation_identity(&target, || Some(sibling)).is_none());
        assert!(observation_identity(&target, || None).is_none());
        target.wecom_web = true;
        assert!(observation_identity(&target, || unreachable!()).is_none());
        target.wecom_web = false;
        target
            .cancelled
            .store(true, std::sync::atomic::Ordering::Release);
        assert!(observation_identity(&target, || unreachable!()).is_none());
    }

    #[test]
    fn final_selection_check_requires_the_original_text() {
        assert!(selection_text_matches("original", Some("original")));
        assert!(!selection_text_matches("original", Some("different")));
        assert!(!selection_text_matches("original", None));
    }

    #[test]
    fn target_validation_error_codes_are_stable_for_the_capsule_layer() {
        assert_eq!(SelectionInsertionTargetValidation::Valid.error_code(), None);
        assert_eq!(
            SelectionInsertionTargetValidation::TargetUnavailable.error_code(),
            Some("selectionPolishTargetUnavailable")
        );
        assert_eq!(
            SelectionInsertionTargetValidation::TargetChanged.error_code(),
            Some("selectionPolishTargetChanged")
        );
        assert_eq!(
            SelectionInsertionTargetValidation::SelectionChanged.error_code(),
            Some("selectionPolishSelectionChanged")
        );
    }

    fn windows_target(seed: usize) -> WindowsSelectionTarget {
        WindowsSelectionTarget {
            foreground_window: seed,
            focused_window: seed + 1,
            foreground_process_id: seed as u32 + 2,
            foreground_thread_id: seed as u32 + 3,
            focused_process_id: seed as u32 + 4,
            focused_thread_id: seed as u32 + 5,
        }
    }

    #[test]
    fn current_cursor_binds_commit_and_cleanup_to_the_new_app_or_control() {
        let original = windows_target(10);
        for focused in [
            windows_target(30),
            WindowsSelectionTarget {
                focused_window: 21,
                ..original
            },
        ] {
            let recorded = SelectionInsertionTarget {
                windows: Some(original),
                ..Default::default()
            };
            let target = DictationTarget::new(recorded.clone());
            let current = SelectionInsertionTarget {
                windows: Some(focused),
                ..Default::default()
            };
            let destination = target.for_delivery(true, || current.clone());
            assert_ne!(destination.ime_submit_target(), recorded.ime_submit_target());
            assert_eq!(destination.ime_submit_target(), current.ime_submit_target());
            assert_eq!(target.active().ime_submit_target(), current.ime_submit_target());
            assert!(std::ptr::eq(
                destination,
                target.for_delivery(true, || panic!("retry must keep its destination")),
            ));
            recorded.cancelled.store(true, std::sync::atomic::Ordering::Release);
            assert!(selection_insertion_target_is_cancelled(destination));
        }
    }

    #[test]
    fn current_cursor_without_focus_never_reuses_the_recorded_window() {
        let target = DictationTarget::new(SelectionInsertionTarget {
            windows: Some(windows_target(10)),
            ..Default::default()
        });
        assert!(target.active().ime_submit_target().is_some());
        let destination = target.for_delivery(true, SelectionInsertionTarget::default);
        assert_eq!(destination.ime_submit_target(), None);
        assert_eq!(target.active().ime_submit_target(), None);
        assert!(!dictation_destination_is_current(destination));
    }

    #[test]
    fn ime_submission_keeps_the_captured_control_after_focus_changes() {
        use crate::windows_ime_ipc::{ImeSubmitRequest, ImeSubmitTarget};

        let mut foreground = SelectionInsertionTarget {
            windows: Some(windows_target(10)),
            ..Default::default()
        };
        let target = DictationTarget::new(foreground.clone());
        let captured = target.for_delivery(false, || panic!("fixed targets must not recapture"));
        let child = ImeSubmitTarget {
            process_id: 14,
            thread_id: 15,
            window_handle: 11,
        };
        let request = ImeSubmitRequest::plain_commit(
            "session".into(),
            "spoken".into(),
            captured.ime_submit_target(),
            1,
        );
        for sibling in [21, 22] {
            foreground.windows.as_mut().unwrap().focused_window = sibling;
            let attempt = request.clone();
            assert_eq!(attempt.op, crate::windows_ime_protocol::ImeSubmitOp::Commit);
            assert_eq!(attempt.target, Some(child));
            assert_ne!(attempt.target, foreground.ime_submit_target());
            assert!(!attempt.allow_same_process_fallback);
        }
        foreground.windows.as_mut().unwrap().focused_thread_id = 0;
        assert_eq!(
            foreground.ime_submit_target(),
            Some(ImeSubmitTarget {
                process_id: 12,
                thread_id: 13,
                window_handle: 10,
            })
        );
        foreground.windows.as_mut().unwrap().foreground_window = 0;
        assert_eq!(foreground.ime_submit_target(), None);
        assert_eq!(
            SelectionInsertionTarget::default().ime_submit_target(),
            None
        );
    }

    #[test]
    fn windows_target_match_rejects_another_control_in_the_same_app() {
        let captured = windows_target(10);
        assert!(windows_selection_targets_match(captured, captured));

        let mut another_control = captured;
        another_control.focused_window += 100;
        assert!(!windows_selection_targets_match(captured, another_control));
    }

    #[test]
    fn windows_requires_a_captured_target_before_contacting_the_provider() {
        assert!(!selection_insertion_target_is_captured(
            &SelectionInsertionTarget::default()
        ));
        assert!(selection_insertion_target_is_captured(
            &SelectionInsertionTarget {
                windows: Some(windows_target(10)),
                windows_app: None,
                ..Default::default()
            }
        ));
    }

    #[test]
    fn windows_reactivation_allows_same_top_level_window_for_dictation_only() {
        assert!(windows_target_matches_for_reactivation(
            0x1001, 4242, 0x1001, 4242, false, false
        ));
        assert!(!windows_target_matches_for_reactivation(
            0x1001, 4242, 0x1001, 4242, false, true
        ));
        assert!(windows_target_matches_for_reactivation(
            0x1001, 4242, 0x1001, 4242, true, true
        ));
        assert!(!windows_target_matches_for_reactivation(
            0x1001, 4242, 0x2002, 4242, false, false
        ));
        assert!(!windows_target_matches_for_reactivation(
            0x1001, 4242, 0x1001, 9999, false, false
        ));
    }

    #[test]
    fn windows_tiered_target_binding_distinguishes_native_vs_clipboard_fallback() {
        let mut target = SelectionInsertionTarget {
            windows: Some(windows_target(10)),
            dictation_control: Some(vec![1, 2, 3]),
            dictation_position: InputPosition::Exact(0, 6),
            ..Default::default()
        };
        assert!(target.is_native_bound());
        target.captured_via_clipboard = true;
        assert!(!target.is_native_bound());
        target.captured_via_clipboard = false;
        target.dictation_position = InputPosition::Unavailable;
        assert!(!target.is_native_bound());
    }

    #[test]
    fn windows_paste_status_mapping_handles_inserted_paste_sent_copied_and_fallback() {
        let mut fallback_calls = 0usize;
        assert_eq!(
            map_selection_paste_status(crate::types::InsertStatus::PasteSent, || {
                fallback_calls += 1;
                Ok(openless_core::InsertOutcome::CopiedFallback)
            })
            .unwrap(),
            openless_core::InsertOutcome::PasteSent
        );
        assert_eq!(fallback_calls, 0);
        assert_eq!(
            map_selection_paste_status(crate::types::InsertStatus::Failed, || {
                fallback_calls += 1;
                Ok(openless_core::InsertOutcome::CopiedFallback)
            })
            .unwrap(),
            openless_core::InsertOutcome::CopiedFallback
        );
        assert_eq!(fallback_calls, 1);
    }

    #[test]
    fn windows_non_native_destination_rejects_control_or_focus_changes_in_same_window() {
        let captured = windows_target(10);
        assert!(non_native_destination_matches(
            captured,
            captured,
            Some(&[1, 2]),
            Some(&[1, 2]),
            Some((0, 5)),
            Some((0, 5)),
        ));

        let mut other_focus = captured;
        other_focus.focused_window += 1;
        assert!(!non_native_destination_matches(
            captured,
            other_focus,
            None,
            None,
            None,
            None,
        ));

        assert!(!non_native_destination_matches(
            captured,
            captured,
            Some(&[1, 2]),
            Some(&[1, 3]),
            None,
            None,
        ));

        assert!(!non_native_destination_matches(
            captured,
            captured,
            Some(&[1, 2]),
            None,
            None,
            None,
        ));

        assert!(!non_native_destination_matches(
            captured,
            captured,
            None,
            None,
            Some((0, 5)),
            Some((2, 5)),
        ));
    }

    #[test]
    fn windows_terminal_detection_blocks_clipboard_reprobe_and_paste() {
        let app = |name: &str| openless_core::app_style_routing::InputApp {
            id: "id".into(),
            name: name.into(),
        };
        assert!(windows_terminal_app(Some(&app("WindowsTerminal"))));
        assert!(windows_terminal_app(Some(&app("pwsh"))));
        assert!(!windows_terminal_app(Some(&app("Code"))));
        assert!(!windows_terminal_app(None));

        let terminal_target = SelectionInsertionTarget {
            windows_app: Some(app("WindowsTerminal")),
            ..Default::default()
        };
        assert!(!can_clipboard_capture_selection(&terminal_target));

        let editor_target = SelectionInsertionTarget {
            windows_app: Some(app("Code")),
            ..Default::default()
        };
        assert!(can_clipboard_capture_selection(&editor_target));
    }
}
