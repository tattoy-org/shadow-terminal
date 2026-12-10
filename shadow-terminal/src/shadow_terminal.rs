//! An in-memory TTY renderer. It takes a stream of PTY output bytes and maintains the visual
//! appearance of a terminal without actually physically rendering it.

use snafu::ResultExt as _;
use tracing::Instrument as _;

/// Wezterm's internal configuration.
#[derive(Debug)]
struct WeztermConfig {
    /// The number of lines to store in the scrollback.
    scrollback: usize,
}

impl wezterm_term::TerminalConfiguration for WeztermConfig {
    fn scrollback_size(&self) -> usize {
        self.scrollback
    }

    fn color_palette(&self) -> wezterm_term::color::ColorPalette {
        wezterm_term::color::ColorPalette::default()
    }
}

/// Config for creating a shadow terminal.
#[expect(
    clippy::exhaustive_structs,
    reason = "
        I just really like the ability to specify config in a struct. As if it were JSON.
        I know that means projects depending on this struct run the risk of unexpected
        breakage when I add a new field. But maybe we can manage those expectations by
        making sure that all example code is based off `Config::default()`?
    "
)]
#[derive(Clone)]
pub struct Config {
    /// Width of terminal.
    pub width: u16,
    /// Height of terminal.
    pub height: u16,
    /// Initial command for PTY, usually the user's `$SHELL`.
    pub command: Vec<std::ffi::OsString>,
    /// The size of ther terminal's scrollback history.
    pub scrollback_size: usize,
    /// The number of lines that each scroll trigger moves.
    pub scrollback_step: usize,
}

impl Default for Config {
    #[inline]
    fn default() -> Self {
        Self {
            width: 100,
            height: 30,
            command: vec!["bash".into()],
            scrollback_size: 1000,
            scrollback_step: 5,
        }
    }
}

/// The various inter-task/thread channels needed to run the shadow terminal and the PTY
/// simultaneously.
#[non_exhaustive]
pub struct Channels {
    /// Internal channel for control messages like shutdown and resize.
    pub control_tx: tokio::sync::broadcast::Sender<crate::Protocol>,
    /// Channel for receiving PTY-like byte output.
    output: PTYLikeOutput,
    /// Internally generated input.
    pub internal_input_tx: Option<tokio::sync::mpsc::Sender<bytes::Bytes>>,
    /// Sends complete snapshots of the current screen state.
    shadow_output: tokio::sync::mpsc::Sender<crate::output::native::Output>,
}

/// Keep track of the metadata for the last sent output.
#[non_exhaustive]
pub struct LastSent {
    /// The unique sequence number of the last change in the Wezterm terminal.
    pub pty_sequence: usize,
    /// The size of the last sent terminal output.
    pub pty_size: (usize, usize),
}

/// PTY output channels. Whether from an internal or external PTY.
#[non_exhaustive]
enum PTYLikeOutput {
    /// PTY output channels for  when the PTY is started internally.
    /// The channel side that receives terminal output updates.
    Internal(
        (
            tokio::sync::mpsc::Sender<bytes::Bytes>,
            tokio::sync::mpsc::Receiver<bytes::Bytes>,
        ),
    ),
    /// The receiving end of a channel that provides the output from an externally managed PTY or
    /// PTY-like process.
    External(tokio::sync::mpsc::Receiver<bytes::Bytes>),
}

/// The special ANSI code that applications send to get a reply with the current cursor position.
const CURSOR_POSITION_REQUEST: &str = "\x1b[6n";

/// Enable the user's terminal's 'application mode'.
const APPLICATION_MODE_START: &str = "\x1b[?1h";

/// Disable the user's terminal's 'application mode'.
const APPLICATION_MODE_END: &str = "\x1b[?1l";

/// The time to wait for more output from the PTY. In microseconds (1000s of a millisecond).
const TIME_TO_WAIT_FOR_MORE_PTY_OUTPUT: u64 = 1000;

/// The start of a synchronized output block (DEC private mode 2026). Applications like `tmux` wrap
/// a whole redraw in a block, so that the terminal only shows the finished frame.
const SYNC_OUTPUT_START: &str = "\x1b[?2026h";

/// The end of a synchronized output block (DEC private mode 2026).
const SYNC_OUTPUT_END: &str = "\x1b[?2026l";

/// The longest time to hold back output for an open synchronized output block. In milliseconds.
/// After this, the output is flushed anyway, so that an application that never sends the end
/// marker cannot freeze the screen.
const SYNC_OUTPUT_TIMEOUT: u64 = 150;

// TODO: Would it be useful to keep the PTY's task handle on here, and `await` it in the main loop,
// so that the PTY module always has time to do its shutdown?
//
/// This is the main Shadow Terminal struct that helps run everything is this crate.
///
/// Instantiating this struct will allow you to have steppable control over the shadow terminal. If you
/// want the shadow terminal to run unhindered, you can use `.run()`, though [`ActiveTerminal`] offers a
/// more convenient ready-made wrapper to interect with a running shadow terminal.
#[non_exhaustive]
pub struct ShadowTerminal {
    /// The Wezterm terminal that does most of the actual work of maintaining the terminal 🙇.
    pub terminal: wezterm_term::Terminal,
    /// The shadow terminal's config.
    pub config: Config,
    /// The various channels needed to run the shadow terminal and its PTY.
    pub channels: Channels,
    /// Accumulated PTY output to help minimise render events.
    pub accumulated_pty_output: bytes::BytesMut,
    /// The timestamp for when to broadcast accumulated PTY output.
    pub wait_for_output_until: Option<tokio::time::Instant>,
    /// When the currently open synchronized output block (mode 2026) was first seen. Used to
    /// enforce [`SYNC_OUTPUT_TIMEOUT`].
    pub sync_output_held_since: Option<tokio::time::Instant>,
    /// The current position of the scollback buffer.
    pub scroll_position: usize,
    /// Metadata about the most recent sent output.
    pub last_sent: LastSent,
}

impl ShadowTerminal {
    /// Create a new Shadow Terminal.
    #[inline]
    pub fn new(
        config: Config,
        ptylike_output: Option<tokio::sync::mpsc::Receiver<bytes::Bytes>>,
        shadow_output: tokio::sync::mpsc::Sender<crate::output::native::Output>,
    ) -> Self {
        let (control_tx, _) = tokio::sync::broadcast::channel(64);
        let output = match ptylike_output {
            Some(output_rx) => PTYLikeOutput::External(output_rx),
            None => PTYLikeOutput::Internal(tokio::sync::mpsc::channel(1)),
        };

        tracing::debug!("Creating the in-memory Wezterm terminal");
        let terminal = wezterm_term::Terminal::new(
            Self::wezterm_size(config.width.into(), config.height.into()),
            std::sync::Arc::new(WeztermConfig {
                scrollback: config.scrollback_size,
            }),
            "Shadow Terminal",
            "O_o",
            Box::<Vec<u8>>::default(),
        );

        let pty_size = (config.width.into(), config.height.into());
        Self {
            terminal,
            config,
            channels: Channels {
                control_tx,
                output,
                internal_input_tx: None,
                shadow_output,
            },
            accumulated_pty_output: bytes::BytesMut::new(),
            wait_for_output_until: None,
            sync_output_held_since: None,
            scroll_position: 0,
            last_sent: LastSent {
                pty_sequence: 0,
                pty_size,
            },
        }
    }

    /// Start the background PTY process.
    #[inline]
    pub(crate) fn start_pty(
        &mut self,
        user_input_rx: tokio::sync::mpsc::Receiver<bytes::Bytes>,
    ) -> Result<
        tokio::task::JoinHandle<Result<(), crate::errors::PTYError>>,
        crate::errors::SteppableTerminalError,
    > {
        let (internal_input_tx, internal_input_rx) = tokio::sync::mpsc::channel(1);
        self.channels.internal_input_tx = Some(internal_input_tx);

        let PTYLikeOutput::Internal((output_tx, _)) = &self.channels.output else {
            snafu::whatever!("Starting a PTY without internal PTY output channels");
        };

        let pty = crate::pty::PTY {
            command: self.config.command.clone(),
            width: self.config.width,
            height: self.config.height,
            control_tx: self.channels.control_tx.clone(),
            output_tx: output_tx.clone(),
        };

        // I don't think the PTY should be run in a standard thread, because it's not actually CPU
        // intensive in terms of the current thread. It runs in an OS sub process, so in theory
        // shouldn't conflict with Tokio's IO-focussed scheduler?
        let current_span = tracing::Span::current();
        Ok(tokio::spawn(async move {
            pty.run(user_input_rx, internal_input_rx)
                .instrument(current_span)
                .await
        }))
    }

    /// Start listening to a stream of PTY bytes and render them to a shadow Termwiz surface.
    #[inline]
    pub async fn run(&mut self) {
        tracing::debug!("Starting Shadow Terminal loop...");

        let mut control_rx = self.channels.control_tx.subscribe();

        tracing::debug!("Starting Shadow Terminal main loop");
        #[expect(
            clippy::integer_division_remainder_used,
            reason = "`tokio::select!` generates this."
        )]
        loop {
            let is_wait = self.wait_for_output_until.is_some();
            let wait_until = self.wait_for_output_until;
            tokio::select! {
                Some(bytes) = self.get_output() => {
                    self.accumulate_pty_output(&bytes);
                },
                () = Self::wait_for_more_pty_output(wait_until), if is_wait => {
                    let result = self.handle_pty_output().await;
                    if let Err(error) = result {
                        tracing::error!("Handling PTY output: {error:?}");
                    }
                }
                Ok(message) = control_rx.recv() => {
                    self.handle_protocol_message(&message).await;
                    if matches!(message, crate::Protocol::End) {
                        break;
                    }
                }
            }
        }

        tracing::debug!("Shadow Terminal loop finished");
    }

    /// Get output from the internal PTY or external PTY-like process.
    async fn get_output(&mut self) -> Option<bytes::Bytes> {
        match &mut self.channels.output {
            PTYLikeOutput::Internal((_, pty_output_rx)) => pty_output_rx.recv().await,
            PTYLikeOutput::External(receiver) => receiver.recv().await,
        }
    }

    /// Get output from the internal PTY or external PTY-like process.
    ///
    /// # Errors
    /// If receiving from the channel fails.
    #[inline]
    pub fn try_get_output(
        &mut self,
    ) -> Result<bytes::Bytes, tokio::sync::mpsc::error::TryRecvError> {
        match &mut self.channels.output {
            PTYLikeOutput::Internal((_, pty_output_rx)) => pty_output_rx.try_recv(),
            PTYLikeOutput::External(receiver) => receiver.try_recv(),
        }
    }

    /// The PTY crate that we use only sends output at 4kb a time. Often, on bigger terminals, a
    /// single change to the PTY can trigger a handful of these payloads. It would be inefficient to
    /// trigger output broadcasts for each mini PTY output. It's better to let the Wezterm terminal
    /// parse all the bytes and only then convert Wezterm's view into a broadcastable surface.
    async fn wait_for_more_pty_output(maybe_wait_until: Option<tokio::time::Instant>) {
        if let Some(wait_until) = maybe_wait_until {
            tokio::time::sleep_until(wait_until).await;
        }
    }

    /// Accumulate PTY outputs.
    fn accumulate_pty_output(&mut self, bytes: &bytes::Bytes) {
        let valid_bytes = match bytes.iter().position(|&byte| byte == 0) {
            #[expect(
                clippy::indexing_slicing,
                reason = "`index` is guaranteed to be within the array."
            )]
            Some(index) => &bytes[..index],
            None => bytes,
        };

        bytes::BufMut::put(&mut self.accumulated_pty_output, valid_bytes);

        let next_output_broadcast = Self::next_flush_time(
            &self.accumulated_pty_output,
            &mut self.sync_output_held_since,
            tokio::time::Instant::now(),
        );
        self.wait_for_output_until = Some(next_output_broadcast);
    }

    /// Decide when the accumulated PTY output should be flushed to the Wezterm terminal.
    ///
    /// Normally that is a short wait for more output. But whilst the accumulated output has a
    /// synchronized output block (mode 2026) that is still open, the flush is held back until
    /// [`SYNC_OUTPUT_TIMEOUT`] after the block was first seen. `held_since` tracks that start time.
    fn next_flush_time(
        accumulated: &[u8],
        held_since: &mut Option<tokio::time::Instant>,
        now: tokio::time::Instant,
    ) -> tokio::time::Instant {
        if Self::is_sync_output_open(accumulated) {
            let started = *held_since.get_or_insert(now);
            return started + tokio::time::Duration::from_millis(SYNC_OUTPUT_TIMEOUT);
        }

        *held_since = None;
        now + tokio::time::Duration::from_micros(TIME_TO_WAIT_FOR_MORE_PTY_OUTPUT)
    }

    /// Whether the bytes end inside a synchronized output block: the last start marker comes
    /// after the last end marker. The markers are searched in the whole accumulated buffer, so a
    /// marker split over 2 PTY reads is still found.
    fn is_sync_output_open(bytes: &[u8]) -> bool {
        let last_start = Self::rfind_subsequence(bytes, SYNC_OUTPUT_START.as_bytes());
        let last_end = Self::rfind_subsequence(bytes, SYNC_OUTPUT_END.as_bytes());
        match (last_start, last_end) {
            (Some(start), Some(end)) => start > end,
            (Some(_), None) => true,
            (None, _) => false,
        }
    }

    /// Find the last occurrence of bytes in bytes.
    fn rfind_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack
            .windows(needle.len())
            .rposition(|window| window == needle)
    }

    /// Find bytes in bytes.
    fn find_subsequence(haystack: &bytes::BytesMut, needle: &bytes::Bytes) -> Option<usize> {
        haystack
            .windows(needle.len())
            .position(|window| window == needle)
    }

    /// Handle bytes from the PTY.
    pub(crate) async fn handle_pty_output(
        &mut self,
    ) -> Result<(), crate::errors::ShadowTerminalError> {
        let bytes = self.accumulated_pty_output.clone();

        if Self::find_subsequence(&bytes, &APPLICATION_MODE_START.into()).is_some() {
            tracing::trace!("Starting terminal 'application mode'");
            crate::output::native::raw_string_direct_to_terminal(APPLICATION_MODE_START)
                .with_whatever_context(|err| {
                    format!("Sending 'application mode start' ANSI code: {err:?}")
                })?;
        }

        if Self::find_subsequence(&bytes, &APPLICATION_MODE_END.into()).is_some() {
            tracing::trace!("APPLICATION_MODE_END");
            crate::output::native::raw_string_direct_to_terminal(APPLICATION_MODE_END)
                .with_whatever_context(|err| {
                    format!("Sending 'application mode end' ANSI code: {err:?}")
                })?;
        }

        self.handle_cursor_position_request(&bytes).await?;
        self.terminal.advance_bytes(&bytes);
        tracing::trace!("Wezterm shadow terminal advanced {} bytes", bytes.len());
        let result = self.send_outputs().await;
        if let Err(error) = result {
            tracing::error!("{error:?}");
        }
        self.accumulated_pty_output.clear();
        self.wait_for_output_until = None;
        self.sync_output_held_since = None;
        Ok(())
    }

    /// Some CLI applications need to know where the current cursor is, so that they can decide how
    /// to draw themselves. They request the cursor position from the host terminal emulator by
    /// sending the special code: `^[6n`. It is the responsibility of the terminal emulator to
    /// respond to this request with another ANSI code containing the coordinates of the cursor.
    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "
            When I set this to `&self` then we get an actual compiler error that the `send()` method
            on the channel is not safe because it's not `Send`. I don't understand this.
        "
    )]
    async fn handle_cursor_position_request(
        &mut self,
        bytes: &bytes::BytesMut,
    ) -> Result<(), crate::errors::ShadowTerminalError> {
        if Self::find_subsequence(bytes, &CURSOR_POSITION_REQUEST.into()).is_none() {
            return Ok(());
        }

        let cursor_position = self.terminal.cursor_pos();
        let response_string = format!("\x1b[{};{}R", cursor_position.y, cursor_position.x);
        let response = bytes::Bytes::from(response_string.clone());

        if let Some(sender) = self.channels.internal_input_tx.as_ref() {
            tracing::debug!(
                "Responding to cursor position request with: {}",
                response_string.replace('\x1b', "^")
            );
            let result = sender.send(response).await;
            if let Err(error) = result {
                snafu::whatever!("Couldn't send internal input: {error:?}");
            }
        }

        Ok(())
    }

    /// Send the current state of the shadow terminal as a Termwiz surface or changeset to whoever
    /// is externally listening.
    async fn send_outputs(&mut self) -> Result<(), crate::errors::ShadowTerminalError> {
        let screen_output =
            self.build_current_output(&crate::output::native::SurfaceKind::Screen)?;
        self.send_output(screen_output).await?;

        if !self.terminal.is_alt_screen_active() {
            let scrollback_output =
                self.build_current_output(&crate::output::native::SurfaceKind::Scrollback)?;
            self.send_output(scrollback_output).await?;
        }

        self.last_sent = LastSent {
            pty_sequence: self.terminal.current_seqno(),
            pty_size: (self.terminal.get_size().cols, self.terminal.get_size().rows),
        };

        Ok(())
    }

    /// Send an individual output: scrollback or screen.
    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "
            Weirdly, we get the following error when `mut` is not used:
              rustc: future cannot be sent between threads safely
              within `shadow_terminal::ShadowTerminal`, the trait `std::marker::Sync` is not implemented for `std::cell::RefCell<termwiz::escape::parser::ParseState>`
              if you want to do aliasing and mutation between multiple threads, use `std::sync::RwLock` instead
        "
    )]
    async fn send_output(
        &mut self,
        output: crate::output::native::Output,
    ) -> Result<(), crate::errors::ShadowTerminalError> {
        let result = self.channels.shadow_output.send(output).await;
        if let Err(error) = result {
            tracing::error!("Sending shadow output: {error:?}");
        }

        Ok(())
    }

    /// Broadcast the shutdown signal. This should exit both the underlying PTY process and the
    /// main `ShadowTerminal` loop.
    ///
    /// # Errors
    /// If the `End` messaage could not be sent.
    #[inline]
    pub fn kill(&self) -> Result<(), crate::errors::ShadowTerminalError> {
        tracing::debug!("`ShadowTerminal.kill()` called");

        self.channels
            .control_tx
            .send(crate::Protocol::End)
            .with_whatever_context(|err| {
                format!("`ShadowTerminal.kill()`: Killing ShadowCouldn't write bytes into PTY's STDIN: {err:?}")
            })?;

        Ok(())
    }

    /// Handle any messages from the internal control protocol.
    async fn handle_protocol_message(&mut self, message: &crate::Protocol) {
        tracing::debug!("Shadow Terminal received protocol message: {message:?}");

        #[expect(clippy::wildcard_enum_match_arm, reason = "It's our internal protocol")]
        match message {
            crate::Protocol::Resize { width, height } => {
                self.terminal.resize(Self::wezterm_size(
                    usize::from(*width),
                    usize::from(*height),
                ));
                tracing::trace!("Wezterm terminal resized to: {width}x{height}");
            }
            crate::Protocol::Scroll(scroll) => {
                match scroll {
                    crate::Scroll::Up => {
                        let size = self.terminal.get_size();
                        let total_lines = self.terminal.screen().scrollback_rows() - size.rows;

                        self.scroll_position += self.config.scrollback_step;
                        self.scroll_position = self.scroll_position.min(total_lines);
                    }
                    crate::Scroll::Down => {
                        if self.scroll_position < self.config.scrollback_step {
                            self.scroll_position = 0;
                        } else {
                            self.scroll_position -= self.config.scrollback_step;
                        }
                    }
                    crate::Scroll::Cancel => {
                        self.scroll_position = 0;
                    }
                }

                let result = self.send_outputs().await;
                if let Err(error) = result {
                    tracing::error!("Couldn't send PTY output from shadow terminal: {error:?}");
                }
            }

            _ => (),
        }
    }

    /// Just a convenience wrapper around the native Wezterm type.
    const fn wezterm_size(width: usize, height: usize) -> wezterm_term::TerminalSize {
        wezterm_term::TerminalSize {
            cols: width,
            rows: height,
            pixel_width: 0,
            pixel_height: 0,
            dpi: 0,
        }
    }

    /// Resize the underlying PTY. That's the only way to send the resquired OS `SIGWINCH`.
    ///
    /// # Errors
    /// If the `Protocol::Resize` message cannot be sent.
    #[inline]
    pub fn resize(
        &mut self,
        width: u16,
        height: u16,
    ) -> Result<(), tokio::sync::broadcast::error::SendError<crate::Protocol>> {
        self.channels
            .control_tx
            .send(crate::Protocol::Resize { width, height })?;
        self.terminal
            .resize(Self::wezterm_size(width.into(), height.into()));
        Ok(())
    }
}

impl Drop for ShadowTerminal {
    #[inline]
    fn drop(&mut self) {
        tracing::trace!("Running ShadowTerminal.drop()");
        self.kill().unwrap_or_else(|error| {
            tracing::debug!("`ShadowTerminal.drop()`: {error:?}");
        });
    }
}

#[cfg(test)]
mod test;
