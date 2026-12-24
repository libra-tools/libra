//! Windows terminal lifecycle via direct `windows-sys` console APIs.
//! Uses the `Win32_System_Console` feature (plan-20260912 MB-02 T-1).

use std::{
    cell::RefCell,
    collections::VecDeque,
    io::{self, Write},
    time::{Duration, Instant},
};

use windows_sys::Win32::{
    Foundation::{
        ERROR_BROKEN_PIPE, HANDLE, INVALID_HANDLE_VALUE, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    Storage::FileSystem::{FILE_TYPE_PIPE, GetFileType, ReadFile},
    System::{
        Console::{
            self, ENABLE_VIRTUAL_TERMINAL_INPUT, ENABLE_VIRTUAL_TERMINAL_PROCESSING,
            GetConsoleMode, GetStdHandle, INPUT_RECORD, KEY_EVENT, PeekConsoleInputW,
            ReadConsoleInputW, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetConsoleMode,
        },
        Pipes::PeekNamedPipe,
        Threading::WaitForSingleObject,
    },
};

use crate::utils::error::{CliError, CliResult, StableErrorCode};

const ENTER_ALT_SCREEN: &[u8] = b"\x1b[?1049h\x1b[?25l";
const LEAVE_ALT_SCREEN: &[u8] = b"\x1b[?1049l\x1b[?25h";
const CONSOLE_READ_BUFFER_BYTES: usize = 64;
const CONSOLE_PEEK_RECORDS: usize = 32;
const PIPE_POLL_SLICE: Duration = Duration::from_millis(5);

thread_local! {
    static PENDING_CONSOLE_BYTES: RefCell<VecDeque<u8>> = const { RefCell::new(VecDeque::new()) };
}

fn console_raw_input_mode(saved_mode: u32) -> u32 {
    (saved_mode
        & !(Console::ENABLE_LINE_INPUT
            | Console::ENABLE_ECHO_INPUT
            | Console::ENABLE_PROCESSED_INPUT))
        | ENABLE_VIRTUAL_TERMINAL_INPUT
}

fn console_vt_output_mode(saved_mode: u32) -> u32 {
    saved_mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING
}

fn standard_handle(selector: u32, label: &str) -> CliResult<HANDLE> {
    // SAFETY: standard handle selectors are constants and GetStdHandle only
    // returns a borrowed handle value.
    let handle = unsafe { GetStdHandle(selector) };
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return Err(
            CliError::fatal(format!("mega2 browser: cannot access the {label} handle"))
                .with_stable_code(StableErrorCode::IoReadFailed),
        );
    }
    Ok(handle)
}

fn console_mode(handle: HANDLE, label: &str) -> CliResult<u32> {
    let mut mode = 0u32;
    // SAFETY: handle was returned by GetStdHandle and mode is writable.
    if unsafe { GetConsoleMode(handle, &mut mode) } == 0 {
        return Err(CliError::fatal(format!(
            "mega2 browser: cannot read {label} mode: {}",
            io::Error::last_os_error()
        ))
        .with_stable_code(StableErrorCode::IoReadFailed));
    }
    Ok(mode)
}

fn set_console_mode(handle: HANDLE, mode: u32, label: &str) -> CliResult<()> {
    // SAFETY: handle came from GetStdHandle and mode is a valid bitmask.
    if unsafe { SetConsoleMode(handle, mode) } == 0 {
        return Err(CliError::fatal(format!(
            "mega2 browser: cannot set {label} mode: {}",
            io::Error::last_os_error()
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed));
    }
    Ok(())
}

/// Console-mode + alternate-screen guard for Windows.
pub struct WindowsTerminalGuard {
    input_handle: HANDLE,
    saved_input_mode: u32,
    output_handle: HANDLE,
    saved_output_mode: u32,
    restored: bool,
}

impl WindowsTerminalGuard {
    pub fn enter() -> CliResult<Self> {
        let input_handle = standard_handle(STD_INPUT_HANDLE, "console input")?;
        let saved_input_mode = console_mode(input_handle, "console input")?;
        let output_handle = standard_handle(STD_OUTPUT_HANDLE, "console output")?;
        let saved_output_mode = console_mode(output_handle, "console output")?;

        set_console_mode(
            input_handle,
            console_raw_input_mode(saved_input_mode),
            "raw console input",
        )?;
        if let Err(error) = set_console_mode(
            output_handle,
            console_vt_output_mode(saved_output_mode),
            "virtual-terminal output",
        ) {
            // SAFETY: restoring the input mode captured before entering.
            let _ = unsafe { SetConsoleMode(input_handle, saved_input_mode) };
            return Err(error);
        }

        PENDING_CONSOLE_BYTES.with(|pending| pending.borrow_mut().clear());
        let guard = Self {
            input_handle,
            saved_input_mode,
            output_handle,
            saved_output_mode,
            restored: false,
        };
        guard.write_all(ENTER_ALT_SCREEN).map_err(|e| {
            CliError::fatal(format!("mega2 browser: cannot enter alternate screen: {e}"))
                .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
        Ok(guard)
    }

    fn write_all(&self, bytes: &[u8]) -> io::Result<()> {
        let mut stdout = io::stdout().lock();
        stdout.write_all(bytes)?;
        stdout.flush()
    }

    /// Best-effort, idempotent restore of both input and output console modes.
    pub fn restore(&mut self) -> io::Result<()> {
        let mut first_error = None;
        if !self.restored {
            self.restored = true;
            if self.write_all(LEAVE_ALT_SCREEN).is_err() {
                first_error = Some(io::Error::other("failed to leave the alternate screen"));
            }
            // SAFETY: these handles and saved modes were captured before enter().
            if unsafe { SetConsoleMode(self.input_handle, self.saved_input_mode) } == 0
                && first_error.is_none()
            {
                first_error = Some(io::Error::last_os_error());
            }
            // SAFETY: as above.
            if unsafe { SetConsoleMode(self.output_handle, self.saved_output_mode) } == 0
                && first_error.is_none()
            {
                first_error = Some(io::Error::last_os_error());
            }
        }
        match first_error {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}

impl Drop for WindowsTerminalGuard {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

fn console_input_handle() -> io::Result<HANDLE> {
    // SAFETY: STD_INPUT_HANDLE is a constant selector.
    let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::other(
            "Windows terminal input handle is unavailable",
        ));
    }
    Ok(handle)
}

fn fill_pending_console_bytes(handle: HANDLE) -> io::Result<()> {
    let mut buffer = [0u8; CONSOLE_READ_BUFFER_BYTES];
    let mut read = 0u32;
    // SAFETY: handle is a live standard input handle, buffer is writable for
    // its full length, and read points to a writable u32.
    let ok = unsafe {
        ReadFile(
            handle,
            buffer.as_mut_ptr().cast(),
            buffer.len() as u32,
            &mut read,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    if read == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "terminal input closed while reading a key",
        ));
    }
    let read = usize::try_from(read).unwrap_or(buffer.len());
    PENDING_CONSOLE_BYTES.with(|pending| {
        pending
            .borrow_mut()
            .extend(buffer[..read.min(buffer.len())].iter().copied());
    });
    Ok(())
}

fn wait_for_console_input(handle: HANDLE, timeout: Duration) -> io::Result<bool> {
    let timeout_ms = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX);
    // SAFETY: handle is a waitable standard input handle.
    let status = unsafe { WaitForSingleObject(handle, timeout_ms) };
    match status {
        WAIT_OBJECT_0 => Ok(true),
        WAIT_TIMEOUT => Ok(false),
        WAIT_FAILED => Err(io::Error::last_os_error()),
        other => Err(io::Error::other(format!(
            "unexpected console input wait status {other}"
        ))),
    }
}

/// Read one byte from the Windows console/pipe stream, blocking until input or
/// EOF. Buffered bytes from an earlier multi-byte read are returned first.
pub(super) fn read_console_byte_blocking() -> io::Result<u8> {
    let handle = console_input_handle()?;
    loop {
        if let Some(byte) = PENDING_CONSOLE_BYTES.with(|pending| pending.borrow_mut().pop_front()) {
            return Ok(byte);
        }
        fill_pending_console_bytes(handle)?;
    }
}

fn is_char_producing_key_event(record: &INPUT_RECORD) -> bool {
    if record.EventType != KEY_EVENT as u16 {
        return false;
    }
    // SAFETY: EventType identifies KeyEvent as the active union field.
    unsafe {
        let key = record.Event.KeyEvent;
        key.bKeyDown != 0 && key.uChar.UnicodeChar != 0
    }
}

fn discard_console_input_records(
    handle: HANDLE,
    records: &mut [INPUT_RECORD],
    count: usize,
) -> io::Result<()> {
    let count = count.min(records.len());
    if count == 0 {
        return Ok(());
    }
    let mut read = 0u32;
    // SAFETY: handle is a console input handle, records is writable for at least
    // `count` entries, and read points to a writable u32.
    let ok = unsafe { ReadConsoleInputW(handle, records.as_mut_ptr(), count as u32, &mut read) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    if read == 0 {
        return Err(io::Error::other(
            "console input queue emptied while discarding non-character events",
        ));
    }
    Ok(())
}

fn read_console_byte_from_console_with_timeout(
    handle: HANDLE,
    timeout: Duration,
) -> io::Result<Option<u8>> {
    let deadline = Instant::now() + timeout;
    let mut records = [INPUT_RECORD::default(); CONSOLE_PEEK_RECORDS];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(None);
        }
        if !wait_for_console_input(handle, remaining)? {
            return Ok(None);
        }
        let mut count = 0u32;
        // SAFETY: handle is a console input handle, records is writable for its
        // full length, and count points to a writable u32.
        let ok = unsafe {
            PeekConsoleInputW(
                handle,
                records.as_mut_ptr(),
                records.len() as u32,
                &mut count,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let count = usize::try_from(count)
            .unwrap_or(records.len())
            .min(records.len());
        if count == 0 {
            continue;
        }
        match records[..count]
            .iter()
            .position(is_char_producing_key_event)
        {
            Some(0) => {
                fill_pending_console_bytes(handle)?;
                return Ok(PENDING_CONSOLE_BYTES.with(|pending| pending.borrow_mut().pop_front()));
            }
            Some(leading) => {
                discard_console_input_records(handle, &mut records, leading)?;
            }
            None => {
                discard_console_input_records(handle, &mut records, count)?;
            }
        }
    }
}

fn read_console_byte_from_pipe_with_timeout(
    handle: HANDLE,
    timeout: Duration,
) -> io::Result<Option<u8>> {
    let deadline = Instant::now() + timeout;
    loop {
        let mut available = 0u32;
        // SAFETY: handle is a live pipe handle and available is writable; the
        // optional buffer and byte-count pointers are null.
        let ok = unsafe {
            PeekNamedPipe(
                handle,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                &mut available,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(ERROR_BROKEN_PIPE as i32) {
                return Ok(None);
            }
            return Err(error);
        }
        if available > 0 {
            fill_pending_console_bytes(handle)?;
            return Ok(PENDING_CONSOLE_BYTES.with(|pending| pending.borrow_mut().pop_front()));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(None);
        }
        std::thread::sleep(PIPE_POLL_SLICE.min(remaining));
    }
}

/// Read one continuation byte within `timeout`, returning `None` when a lone
/// Escape key has no follow-up byte in time.
pub(super) fn read_console_byte_with_timeout(timeout: Duration) -> io::Result<Option<u8>> {
    if let Some(byte) = PENDING_CONSOLE_BYTES.with(|pending| pending.borrow_mut().pop_front()) {
        return Ok(Some(byte));
    }
    let handle = console_input_handle()?;
    let mut mode = 0u32;
    // SAFETY: handle is live and mode is writable.
    if unsafe { GetConsoleMode(handle, &mut mode) } != 0 {
        return read_console_byte_from_console_with_timeout(handle, timeout);
    }
    // SAFETY: GetFileType only inspects the live handle.
    if unsafe { GetFileType(handle) } == FILE_TYPE_PIPE {
        return read_console_byte_from_pipe_with_timeout(handle, timeout);
    }
    if !wait_for_console_input(handle, timeout)? {
        return Ok(None);
    }
    fill_pending_console_bytes(handle)?;
    Ok(PENDING_CONSOLE_BYTES.with(|pending| pending.borrow_mut().pop_front()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn console_mode_helpers_enable_virtual_terminal_and_preserve_other_bits() {
        const OTHER_BIT: u32 = 1 << 20;
        let saved_input = Console::ENABLE_LINE_INPUT
            | Console::ENABLE_ECHO_INPUT
            | Console::ENABLE_PROCESSED_INPUT
            | OTHER_BIT;
        let raw = console_raw_input_mode(saved_input);
        assert_eq!(
            raw & (Console::ENABLE_LINE_INPUT
                | Console::ENABLE_ECHO_INPUT
                | Console::ENABLE_PROCESSED_INPUT),
            0
        );
        assert_ne!(raw & ENABLE_VIRTUAL_TERMINAL_INPUT, 0);
        assert_ne!(raw & OTHER_BIT, 0);

        let output = console_vt_output_mode(Console::ENABLE_PROCESSED_OUTPUT | OTHER_BIT);
        assert_ne!(output & Console::ENABLE_PROCESSED_OUTPUT, 0);
        assert_ne!(output & ENABLE_VIRTUAL_TERMINAL_PROCESSING, 0);
        assert_ne!(output & OTHER_BIT, 0);
    }

    fn key_event_record(key_down: bool, unicode_char: u16) -> INPUT_RECORD {
        use windows_sys::Win32::System::Console::{
            INPUT_RECORD_0, KEY_EVENT_RECORD, KEY_EVENT_RECORD_0,
        };

        INPUT_RECORD {
            EventType: KEY_EVENT as u16,
            Event: INPUT_RECORD_0 {
                KeyEvent: KEY_EVENT_RECORD {
                    bKeyDown: if key_down { 1 } else { 0 },
                    uChar: KEY_EVENT_RECORD_0 {
                        UnicodeChar: unicode_char,
                    },
                    ..KEY_EVENT_RECORD::default()
                },
            },
        }
    }

    #[test]
    fn char_producing_key_event_requires_key_down_and_unicode_char() {
        use windows_sys::Win32::System::Console::{
            FOCUS_EVENT, INPUT_RECORD_0, MOUSE_EVENT, WINDOW_BUFFER_SIZE_EVENT,
        };

        assert!(is_char_producing_key_event(&key_event_record(
            true,
            u16::from(b'a')
        )));
        assert!(!is_char_producing_key_event(&key_event_record(
            false,
            u16::from(b'a')
        )));
        assert!(!is_char_producing_key_event(&key_event_record(true, 0)));
        for event_type in [MOUSE_EVENT, WINDOW_BUFFER_SIZE_EVENT, FOCUS_EVENT] {
            let record = INPUT_RECORD {
                EventType: event_type as u16,
                Event: INPUT_RECORD_0::default(),
            };
            assert!(!is_char_producing_key_event(&record));
        }
    }
}
