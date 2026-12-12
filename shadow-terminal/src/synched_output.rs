//! Synchronized Output (aka Batched Rendering) is a terminal standard to batch rendering commands
//! so that the user perceives them as all happening at once.
//!
//! See: <https://github.com/contour-terminal/vt-extensions/blob/master/synchronized-output.md>

/// The time to wait for more output from the PTY. In microseconds (1000s of a millisecond).
pub const TIME_TO_WAIT_FOR_MORE_PTY_OUTPUT: u64 = 1000;

/// The start of a synchronized output block (DEC private mode 2026). Applications like `tmux` wrap
/// a whole redraw in a block, so that the terminal only shows the finished frame.
const SYNC_OUTPUT_START: &str = "\x1b[?2026h";

/// The end of a synchronized output block (DEC private mode 2026).
const SYNC_OUTPUT_END: &str = "\x1b[?2026l";

/// The longest time to hold back output for an open synchronized output block. In milliseconds.
/// After this, the output is flushed anyway, so that an application that never sends the end
/// marker cannot freeze the screen.
const SYNC_OUTPUT_TIMEOUT: u64 = 150;

/// Whether the bytes end inside a synchronized output block: the last start marker comes
/// after the last end marker. The markers are searched in the whole accumulated buffer, so a
/// marker split over 2 PTY reads is still found.
pub fn is_sync_output_open(bytes: &[u8]) -> bool {
    let last_start = rfind_subsequence(bytes, SYNC_OUTPUT_START.as_bytes());
    let last_end = rfind_subsequence(bytes, SYNC_OUTPUT_END.as_bytes());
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

// #![expect(clippy::print_stderr, reason = "Tests aren't so strict")]
#[cfg(test)]
mod test {

    use crate::shadow_terminal::ShadowTerminal as Shadow;

    /// Run the flush decision and return how long after `now` the flush is due.
    fn flush_delay(
        accumulated: &[u8],
        held_since: &mut Option<tokio::time::Instant>,
        now: tokio::time::Instant,
    ) -> tokio::time::Duration {
        super::next_flush_time(accumulated, held_since, now) - now
    }

    #[test]
    fn closed_block_is_not_open() {
        assert!(!super::is_sync_output_open(
            b"a\x1b[?2026hframe\x1b[?2026lb"
        ));
    }

    #[test]
    fn no_markers_is_not_open() {
        assert!(!super::is_sync_output_open(b"plain output"));
        assert!(!super::is_sync_output_open(b""));
    }

    #[test]
    fn open_block_is_open() {
        assert!(super::is_sync_output_open(b"a\x1b[?2026hhalf a frame"));
    }

    #[test]
    fn end_marker_alone_is_not_open() {
        assert!(!super::is_sync_output_open(b"tail\x1b[?2026l"));
    }

    #[test]
    fn repeated_pairs_use_the_last_marker() {
        let closed = b"\x1b[?2026hone\x1b[?2026l\x1b[?2026htwo\x1b[?2026l";
        assert!(!super::is_sync_output_open(closed));

        let open = b"\x1b[?2026hone\x1b[?2026l\x1b[?2026htwo";
        assert!(super::is_sync_output_open(open));
    }

    #[test]
    fn nested_start_markers_close_on_one_end() {
        let bytes = b"\x1b[?2026h\x1b[?2026hinner\x1b[?2026l";
        assert!(!super::is_sync_output_open(bytes));
    }

    #[test]
    fn marker_split_over_two_reads_is_found() {
        let mut accumulated = b"frame\x1b[?20".to_vec();
        assert!(!super::is_sync_output_open(&accumulated));
        accumulated.extend_from_slice(b"26hhalf a frame");
        assert!(super::is_sync_output_open(&accumulated));

        accumulated.extend_from_slice(b"\x1b[?202");
        assert!(super::is_sync_output_open(&accumulated));
        accumulated.extend_from_slice(b"6l");
        assert!(!super::is_sync_output_open(&accumulated));
    }

    #[tokio::test]
    async fn closed_block_flushes_after_the_normal_wait() {
        let now = tokio::time::Instant::now();
        let mut held_since = None;
        let closed_delay = flush_delay(b"\x1b[?2026hframe\x1b[?2026l", &mut held_since, now);
        assert_eq!(
            closed_delay,
            tokio::time::Duration::from_micros(
                crate::shadow_terminal::TIME_TO_WAIT_FOR_MORE_PTY_OUTPUT
            )
        );
        assert_eq!(held_since, None);
    }

    #[tokio::test]
    async fn open_block_is_held_until_the_timeout() {
        let start = tokio::time::Instant::now();
        let mut held_since = None;
        let timeout = tokio::time::Duration::from_millis(super::SYNC_OUTPUT_TIMEOUT);

        let first_delay = flush_delay(b"\x1b[?2026hhalf", &mut held_since, start);
        assert_eq!(first_delay, timeout);

        // More output arrives 100ms later and the block is still open: the deadline does not
        // move, so the remaining wait is shorter.
        let later = start + tokio::time::Duration::from_millis(100);
        let later_delay = flush_delay(b"\x1b[?2026hhalf more", &mut held_since, later);
        assert_eq!(later_delay, tokio::time::Duration::from_millis(50));

        // Once the timeout has passed the flush is already due.
        let overdue = start + tokio::time::Duration::from_millis(200);
        let deadline = Shadow::next_flush_time(b"\x1b[?2026hhalf more", &mut held_since, overdue);
        assert!(deadline <= overdue);
    }

    #[tokio::test]
    async fn closing_the_block_returns_to_the_normal_wait() {
        let start = tokio::time::Instant::now();
        let mut held_since = None;
        flush_delay(b"\x1b[?2026hhalf", &mut held_since, start);
        assert!(held_since.is_some());

        let later = start + tokio::time::Duration::from_millis(10);
        let closed_delay = flush_delay(b"\x1b[?2026hhalf\x1b[?2026l", &mut held_since, later);
        assert_eq!(
            closed_delay,
            tokio::time::Duration::from_micros(super::TIME_TO_WAIT_FOR_MORE_PTY_OUTPUT)
        );
        assert_eq!(held_since, None);
    }

    /// The cursor position that a screen output reports.
    fn cursor_of(output: &crate::output::native::Output) -> Option<(usize, usize)> {
        use crate::output::native::{CompleteSurface, Output, SurfaceDiff};
        match output {
            Output::Complete(CompleteSurface::Screen(screen)) => {
                Some(screen.surface.cursor_position())
            }
            Output::Diff(SurfaceDiff::Screen(diff)) => usize::try_from(diff.cursor.y)
                .ok()
                .map(|y| (diff.cursor.x, y)),
            Output::Diff(SurfaceDiff::Scrollback(_))
            | Output::Complete(CompleteSurface::Scrollback(_)) => None,
        }
    }

    /// Run a tmux that redraws its other pane and status bar in synchronized output blocks inside
    /// the shadow terminal. Check that no emitted screen snapshot has the cursor away from the
    /// resting place of the active, idle pane.
    ///
    /// Needs `tmux` (3.4 or newer) so it is not part of the normal run:
    /// `cargo test -p shadow-terminal tmux_sync_output -- --ignored --nocapture`
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs tmux"]
    #[cfg(not(target_os = "windows"))]
    async fn tmux_sync_output_keeps_the_cursor_at_rest() {
        const SOCKET: &str = "shadow-terminal-sync-proof";
        let tmux = |args: &[&str]| {
            std::process::Command::new("tmux")
                .args(["-L", SOCKET])
                .args(args)
                .output()
                .unwrap()
        };

        let directory = std::env::temp_dir().join("shadow-terminal-sync-proof");
        std::fs::create_dir_all(&directory).unwrap();
        let config_path = directory.join("tmux.conf");
        std::fs::write(
            &config_path,
            "set -as terminal-features \",xterm*:sync\"\nset -g status-interval 1\n",
        )
        .unwrap();

        let config = crate::shadow_terminal::Config {
            width: 100,
            height: 30,
            command: [
                "env",
                "TERM=xterm-256color",
                "tmux",
                "-L",
                SOCKET,
                "-f",
                config_path.to_str().unwrap(),
                "new-session",
                "-x",
                "100",
                "-y",
                "30",
                "while true; do date; sleep 0.05; done",
                ";",
                "split-window",
                "-h",
                "cat",
            ]
            .iter()
            .map(std::convert::Into::into)
            .collect(),
            ..crate::shadow_terminal::Config::default()
        };
        let mut active = crate::active_terminal::ActiveTerminal::start_with_pty(config).unwrap();

        // Let the layout settle.
        let settle = tokio::time::Instant::now() + tokio::time::Duration::from_secs(2);
        while tokio::time::Instant::now() < settle {
            drop(
                tokio::time::timeout(
                    tokio::time::Duration::from_millis(100),
                    active.surface_output_rx.recv(),
                )
                .await,
            );
        }

        let mut cursors = Vec::new();
        let end = tokio::time::Instant::now() + tokio::time::Duration::from_secs(5);
        while tokio::time::Instant::now() < end {
            let received = tokio::time::timeout(
                tokio::time::Duration::from_millis(100),
                active.surface_output_rx.recv(),
            )
            .await;
            if let Ok(Some(output)) = received {
                if let Some(cursor) = cursor_of(&output) {
                    cursors.push(cursor);
                }
            }
        }

        let format = "#{pane_left} #{pane_top} #{cursor_x} #{cursor_y} #{pane_active}";
        let listing = tmux(&["list-panes", "-F", format]);
        let panes = String::from_utf8_lossy(&listing.stdout).to_string();
        tmux(&["kill-server"]);
        drop(active.kill());

        let resting = panes
            .lines()
            .find_map(|line| {
                let numbers: Vec<usize> = line
                    .split_whitespace()
                    .filter_map(|word| word.parse().ok())
                    .collect();
                let [left, top, cursor_x, cursor_y, 1] = numbers.as_slice() else {
                    return None;
                };
                Some((left + cursor_x, top + cursor_y))
            })
            .unwrap();
        let off_rest = cursors.iter().filter(|cursor| **cursor != resting).count();
        eprintln!(
            "snapshots: {}, resting cursor: {}x{}, snapshots with the cursor elsewhere: {off_rest}",
            cursors.len(),
            resting.0,
            resting.1
        );
        assert!(cursors.len() > 10, "too few snapshots: {}", cursors.len());
        assert_eq!(off_rest, 0);
    }
}
