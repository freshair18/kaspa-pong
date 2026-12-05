//! A small terminal frontend on its own thread: RPC latency never blocks keys
//! or quitting. Local paddle previews reconcile with accepted chain state.
use super::{
    ascii,
    engine::*,
    node::{
        audit::{ReorgEvent, TransactionRecord},
        fees::coins,
        tracker::Stage,
    },
    terminal::{PromptKey, Terminal},
};
use std::{
    io::BufRead,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

// Local intent survives RPC delays and unavailable lanes until accepted or the match ends.
pub const SNAPSHOT_LIFETIME: Duration = Duration::from_secs(10);
pub const FINAL_BOARD_HOLD: Duration = Duration::from_secs(2);
pub const PLAYBACK_INITIAL_BUFFER_DAA: u64 = 2;
pub const PLAYBACK_MAX_BUFFER_DAA: u64 = 15;
static PLAYBACK_BASE: AtomicU64 = AtomicU64::new(PLAYBACK_INITIAL_BUFFER_DAA);
pub fn playback_base() -> u64 {
    PLAYBACK_BASE.load(Ordering::Relaxed)
}
pub fn set_playback_base(value: u64) {
    PLAYBACK_BASE.store(value.min(PLAYBACK_MAX_BUFFER_DAA), Ordering::Relaxed);
}
pub const DEFAULT_AUTO_ACCEPT_SECONDS: u64 = 5;
static AUTO_ACCEPT_SECONDS: AtomicU64 = AtomicU64::new(DEFAULT_AUTO_ACCEPT_SECONDS);
pub fn auto_accept_seconds() -> u64 {
    AUTO_ACCEPT_SECONDS.load(Ordering::Relaxed)
}
pub fn set_auto_accept_seconds(seconds: u64) {
    AUTO_ACCEPT_SECONDS.store(seconds, Ordering::Relaxed);
}
pub const MOVEMENT_BATCH_WINDOW: Duration = Duration::from_millis(250);
pub const MAX_MOVE_BATCH_MS: u64 = 1000;
static MOVE_BATCH_MS: AtomicU64 = AtomicU64::new(MOVEMENT_BATCH_WINDOW.as_millis() as u64);

pub fn move_batch_ms() -> u64 {
    MOVE_BATCH_MS.load(Ordering::Relaxed)
}

pub fn set_move_batch_ms(ms: u64) {
    MOVE_BATCH_MS.store(ms.min(MAX_MOVE_BATCH_MS), Ordering::Relaxed);
}

#[cfg(test)]
mod movement_collection_tests {
    use super::*;
    use std::collections::VecDeque;
    #[test]
    fn fees_stay_visible_during_notices_with_transaction_panels() {
        let mut rows = vec!["PONG".into(), "LEFT 0 : 0 RIGHT".into(), "batches".into(), format!("+{}+", "-".repeat(64))];
        rows.extend((0..16).map(|_| "|court|".into()));
        rows.extend([format!("+{}+", "-".repeat(64)), "controls".into(), "LEFT PADDLE HIT".into(), "input status".into()]);
        let spending = Spending { paid: 123_456_789, pending: 10_000_000, complete: true };
        let frame = live_fee_header(&rows.join("\n"), Some(&spending), "TKAS");
        for height in [21, 23, 25, 28] {
            let screen = crate::terminal::ScreenFrame::compose(&frame, Some("ACCEPTED MOVE\ntxid"), None, (80, height));
            let text = screen.rows.iter().map(|r| r.text.as_str()).collect::<Vec<_>>().join("\n");
            assert!(text.contains("Total fees paid: 1.23456789 TKAS | pending 0.10000000 TKAS"), "{text}");
            assert_eq!(screen.rows[0].style, crate::terminal::RowStyle::Heading);
            assert!(text.contains("txid"));
            assert_eq!(text.matches("|court|").count(), 16);
        }
        let spending = Spending { paid: 123_456_789, pending: 0, complete: true };
        assert_eq!(live_fee_header("PONG", Some(&spending), "TKAS"), "Total fees paid: 1.23456789 TKAS | PONG");
        for frame in ["Waiting for a coherent game clock", "LEAVE MATCH?\n\nYour game continues."] {
            let frame = live_fee_header(frame, Some(&spending), "TKAS");
            let screen = crate::terminal::ScreenFrame::compose(&frame, Some("ACCEPTED MOVE\ntxid"), None, (60, 8));
            assert!(screen.rows[0].text.contains("Total fees paid: 1.23456789 TKAS"));
        }
    }
    #[test]
    fn failed_preparation_restores_unsent_input_without_losing_its_target() {
        let movement = Movement { direction: 1, pressed: Instant::now() };
        let tx = kaspa_consensus_core::Hash::from_bytes([20; 32]);
        let mut preview = InputPreview::default();
        preview.push(movement.clone());
        preview.submitted(movement.pressed, tx);
        preview.release_prepared(tx);
        assert!(preview.unissued_batch(&[movement]));
        assert_eq!(preview.paddle(&World::opening(vec![], vec![]), 0, &[], Instant::now()), (17, 1));
    }
    #[test]
    fn fast_iteration_preview_waits_for_renderer_and_code_rows_keep_their_colour() {
        let ui = Frontend::new(false, false, 0, "testnet-10", Arc::new(AtomicBool::new(true))).unwrap();
        let movement = Movement { direction: 1, pressed: Instant::now() };
        let tx = kaspa_consensus_core::Hash::from_bytes([19; 32]);
        {
            let mut p = ui.preview.lock().unwrap();
            p.push(movement.clone());
            p.submitted(movement.pressed, tx);
        }
        let old = World::opening(vec![], vec![]);
        let mut new = old.clone();
        new.left_y += 1;
        ui.prune_unsent(&mut VecDeque::new(), &new, 0, &[tx]);
        let mut p = ui.preview.lock().unwrap();
        assert_eq!(p.paddle(&old, 0, &[], Instant::now()), (17, 1));
        assert_eq!(p.paddle(&new, 0, &[tx], Instant::now()), (17, 0));
        drop(p);
        let frame = wrap_rematch_frame("CODE: abcdefgh abcdefgh abcdefgh abcdefgh\nEsc: back", 23);
        let screen = crate::terminal::ScreenFrame::compose(&frame, None, None, (24, 10));
        let code_rows = screen.rows.iter().take_while(|r| !r.text.starts_with("Esc:"));
        assert!(code_rows.count() > 1);
        assert!(
            screen.rows.iter().take_while(|r| !r.text.starts_with("Esc:")).all(|r| r.style == crate::terminal::RowStyle::GameCode)
        );
        let screen = crate::terminal::ScreenFrame::compose(
            "Wallet address:\nkaspatest:abc123\ndef456\nPlayer public key:\nab12cd34",
            None,
            None,
            (30, 8),
        );
        assert_eq!(screen.rows[1].style, crate::terminal::RowStyle::Address);
        assert_eq!(screen.rows[2].style, crate::terminal::RowStyle::Address);
        assert_eq!(screen.rows[4].style, crate::terminal::RowStyle::PublicKey);
    }
    fn press(preview: &mut InputPreview, queue: &mut VecDeque<Movement>, at: Instant, direction: i64) {
        let movement = Movement { pressed: at, direction };
        preview.push(movement.clone());
        queue.push_back(movement);
    }
    #[test]
    fn first_press_waits_exactly_one_collection_window() {
        let now = Instant::now();
        let mut preview = InputPreview::default();
        let mut queue = VecDeque::new();
        press(&mut preview, &mut queue, now, 1);
        assert!(preview.ready_movement_batch(&queue, now).is_empty());
        assert!(preview.ready_movement_batch(&queue, now + Duration::from_millis(100)).is_empty());
        assert!(preview.ready_movement_batch(&queue, now + Duration::from_millis(249)).is_empty());
        assert_eq!(preview.ready_movement_batch(&queue, now + Duration::from_millis(250)).len(), 1);
    }
    #[test]
    fn unbatched_movement_registers_only_fresh_presses() {
        use crate::terminal::{GameplayCommand, PromptKeyFilter};
        use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

        let now = Instant::now();
        let key = |kind| KeyEvent::new_with_kind(KeyCode::Char('w'), KeyModifiers::NONE, kind);
        let mut keys = PromptKeyFilter::new(true);
        let mut preview = InputPreview::with_window(Duration::ZERO);
        for (offset, kind, expected) in [
            (0, KeyEventKind::Press, true),
            (1, KeyEventKind::Press, false),
            (2, KeyEventKind::Repeat, false),
            (3, KeyEventKind::Release, false),
            (4, KeyEventKind::Press, true),
        ] {
            let pressed = now + Duration::from_millis(offset);
            let accepted = keys.gameplay_with_repeat(key(kind), pressed).is_some_and(|(command, repeated)| {
                assert_eq!(command, GameplayCommand::Up);
                preview.register_move(Movement { direction: -1, pressed }, repeated)
            });
            assert_eq!(accepted, expected);
        }
        assert_eq!(preview.inputs.len(), 2);
        assert_eq!(preview.toggle_move_batching(), Duration::ZERO);
        let pressed = now + Duration::from_millis(5);
        let (_, repeated) = keys.gameplay_with_repeat(key(KeyEventKind::Repeat), pressed).unwrap();
        assert!(!preview.register_move(Movement { direction: -1, pressed }, repeated));
    }

    #[test]
    fn configurable_window_and_toggle_preserve_queued_groups() {
        let now = Instant::now();
        let mut preview = InputPreview::with_window(Duration::from_millis(40));
        let mut queue = VecDeque::new();
        press(&mut preview, &mut queue, now, 1);
        press(&mut preview, &mut queue, now + Duration::from_millis(1), 1);
        assert_eq!(preview.toggle_move_batching(), Duration::ZERO);
        let later = now + Duration::from_millis(5);
        press(&mut preview, &mut queue, later, 1);
        press(&mut preview, &mut queue, later + Duration::from_millis(1), 1);
        assert!(preview.ready_movement_batch(&queue, now + Duration::from_millis(39)).is_empty());
        assert_eq!(preview.ready_movement_batch(&queue, now + Duration::from_millis(40)).len(), 2);
        queue.drain(..2);
        assert_eq!(preview.ready_movement_batch(&queue, later + Duration::from_millis(1)).len(), 1);
        assert_eq!(preview.toggle_move_batching(), Duration::from_millis(40));
    }

    #[test]
    fn repeats_grow_the_batch_without_restarting_its_deadline() {
        let now = Instant::now();
        let mut preview = InputPreview::default();
        let mut queue = VecDeque::new();
        for age in [0, 100, 200, 249] {
            press(&mut preview, &mut queue, now + Duration::from_millis(age), 1);
        }
        assert!(preview.ready_movement_batch(&queue, now + Duration::from_millis(249)).is_empty());
        press(&mut preview, &mut queue, now + Duration::from_millis(250), 1);
        assert_eq!(preview.ready_movement_batch(&queue, now + MOVEMENT_BATCH_WINDOW).len(), 5);
        press(&mut preview, &mut queue, now + Duration::from_millis(251), 1);
        assert_eq!(preview.ready_movement_batch(&queue, now + Duration::from_millis(251)).len(), 6);
        assert_eq!(preview.ready_movement_batch(&queue, now + Duration::from_secs(1)).len(), 6);
    }
    #[test]
    fn delayed_autorepeat_can_join_a_still_unissued_batch() {
        let now = Instant::now();
        let mut preview = InputPreview::default();
        let mut queue = VecDeque::new();
        press(&mut preview, &mut queue, now, 1);
        assert_eq!(preview.ready_movement_batch(&queue, now + MOVEMENT_BATCH_WINDOW).len(), 1);
        for age in [500, 530, 560] {
            press(&mut preview, &mut queue, now + Duration::from_millis(age), 1);
        }
        assert_eq!(preview.ready_movement_batch(&queue, now + Duration::from_millis(560)).len(), 4);
        queue.pop_front();
        assert!(preview.ready_movement_batch(&queue, now + Duration::from_millis(749)).is_empty());
        assert_eq!(preview.ready_movement_batch(&queue, now + Duration::from_millis(750)).len(), 3);
    }
    #[test]
    fn full_batch_can_send_early_and_direction_changes_stay_separate() {
        let now = Instant::now();
        let mut preview = InputPreview::default();
        let mut queue = VecDeque::new();
        for age in 0..30 {
            press(&mut preview, &mut queue, now + Duration::from_millis(age), 1);
        }
        assert_eq!(preview.ready_movement_batch(&queue, now + Duration::from_millis(29)).len(), 27);
        queue.clear();
        preview.clear();
        press(&mut preview, &mut queue, now, 1);
        press(&mut preview, &mut queue, now + Duration::from_millis(20), -1);
        assert_eq!(preview.ready_movement_batch(&queue, now + MOVEMENT_BATCH_WINDOW).len(), 1);
    }
    #[test]
    fn issued_retry_has_no_new_delay_and_keeps_its_original_members() {
        let now = Instant::now();
        let mut preview = InputPreview::default();
        let mut queue = VecDeque::new();
        for age in [0, 20, 40] {
            press(&mut preview, &mut queue, now + Duration::from_millis(age), -1);
        }
        let transaction = kaspa_consensus_core::Hash::from_bytes([8; 32]);
        for movement in &queue {
            preview.submitted(movement.pressed, transaction);
            preview.requeue(movement);
        }
        press(&mut preview, &mut queue, now + Duration::from_millis(60), -1);
        assert_eq!(preview.ready_movement_batch(&queue, now + Duration::from_millis(60)).len(), 3);
        assert_eq!(preview.ready_movement_batch(&queue, now + Duration::from_secs(1)).len(), 3);
        for movement in queue.iter().take(3) {
            preview.submitted(movement.pressed, transaction);
            preview.requeue(movement);
        }
        assert_eq!(preview.ready_movement_batch(&queue, now + Duration::from_secs(1)).len(), 3);
    }
    #[test]
    fn collection_wait_keeps_preview_and_unsent_cancellation_immediate() {
        let now = Instant::now();
        let world = World::opening(vec![1; 32], vec![2; 32]);
        let mut preview = InputPreview::default();
        let mut queue = VecDeque::new();
        press(&mut preview, &mut queue, now, 1);
        assert!(preview.ready_movement_batch(&queue, now).is_empty());
        assert_eq!(preview.paddle(&world, 0, &[], now), (world.left_y + 1, 1));
        let opposite = now + Duration::from_millis(1);
        press(&mut preview, &mut queue, opposite, -1);
        assert!(preview.ready_movement_batch(&queue, opposite).is_empty());
        assert_eq!(preview.cancel_unsent(&mut queue, &world, 0, &[]), 2);
        assert!(queue.is_empty());
        assert_eq!(preview.paddle(&world, 0, &[], opposite), (world.left_y, 0));
    }

    #[test]
    fn cancellation_inspection_keeps_intent_reserved_and_prunes_boundary_noops() {
        let now = Instant::now() - Duration::from_secs(1);
        let mut world = World::opening(vec![], vec![]);
        let mut preview = InputPreview::default();
        let mut queue = VecDeque::new();
        press(&mut preview, &mut queue, now, 1);
        let prepared = preview.ready_movement_batch(&queue, Instant::now());
        press(&mut preview, &mut queue, now + Duration::from_millis(300), 1);
        assert!(!InputPreview::same_batch(&prepared, &preview.batch_after_cancellation(&queue, &world, 0, &[])));
        press(&mut preview, &mut queue, now + Duration::from_millis(301), -1);
        press(&mut preview, &mut queue, now + Duration::from_millis(302), -1);
        assert!(preview.batch_after_cancellation(&queue, &world, 0, &[]).is_empty());
        assert_eq!(queue.len(), 4, "inspection alone cannot release reserved intent");
        assert_eq!(preview.cancel_unsent(&mut queue, &world, 0, &[]), 4);
        world.left_y = PADDLE_MAX_Y;
        for age in 0..100 {
            press(&mut preview, &mut queue, now + Duration::from_millis(age), 1);
        }
        assert_eq!(preview.cancel_unsent(&mut queue, &world, 0, &[]), 100);
        assert!(queue.is_empty());
        assert_eq!(preview.paddle(&world, 0, &[], Instant::now()), (PADDLE_MAX_Y, 0));
    }

    #[test]
    fn final_capture_drains_and_commits_under_the_enqueue_mutex() {
        let (send, input) = mpsc::channel();
        let preview = Arc::new(Mutex::new(InputPreview::default()));
        let ui = Frontend {
            input,
            quit: Arc::new(AtomicBool::new(false)),
            navigation: Arc::new(tokio::sync::Notify::new()),
            stop: Arc::new(AtomicBool::new(false)),
            display: None,
            worker: None,
            clock: Arc::new(Mutex::new(None)),
            preview: preview.clone(),
            rematch: Arc::new(Mutex::new(RematchShared::default())),
        };
        let movement = Movement { pressed: Instant::now() - Duration::from_secs(1), direction: 1 };
        {
            let mut state = preview.lock().unwrap();
            state.push(movement.clone());
            send.send(movement).unwrap();
        }
        let mut queue = VecDeque::new();
        let (count, received) = ui.with_inputs(&mut queue, |state, queue| {
            assert!(preview.try_lock().is_err(), "enqueue cannot interleave with the final commit");
            assert_eq!(queue.len(), 1);
            let batch = state.ready_movement_batch(queue, Instant::now());
            assert_eq!(batch.len(), 1);
            state.submitted(batch[0].pressed, kaspa_consensus_core::Hash::from_bytes([9; 32]));
            queue.pop_front();
            batch.len()
        });
        assert_eq!(count, 1);
        assert_eq!(received.len(), 1);
        assert!(queue.is_empty());
        assert!(preview.try_lock().is_ok());
    }
}

/// Approval decoders are shared with tests; only a fresh prompt Enter approves.
pub fn review_key(key: PromptKey) -> Option<bool> {
    match key {
        PromptKey::Enter => Some(true),
        PromptKey::Back | PromptKey::Exit | PromptKey::Character('q' | 'Q') => Some(false),
        _ => None,
    }
}
pub fn review_decision(key: PromptKey, ready: bool) -> Option<bool> {
    match review_key(key) {
        Some(true) if !ready => None,
        decision => decision,
    }
}
/// Empty input is EOF, not approval. Whitespace or other text also rejects.
pub fn review_line(line: &str) -> bool {
    matches!(line, "\n" | "\r\n")
}
pub fn review_frame(review: &str, status: &str, approved: bool, ready: bool, auto_accept_remaining: Option<u64>) -> String {
    let controls = if approved {
        "JOIN CONFIRMED\nContinuing approved game setup.\nEsc: return; authorized transactions may still finish."
    } else if !ready {
        "PREPARING YOUR GAME - PLEASE WAIT\nWait for confirmation to become available.\nEsc: cancel."
    } else if auto_accept_remaining.is_some() {
        ">>> Enter: join now and lock the shown stake, or wait <<<\nAuto-accept sends your stake when the countdown ends.\nEsc/q: cancel."
    } else {
        ">>> Enter: join and lock the shown stake <<<\nNetwork fees are additional.\nEsc/q: cancel."
    };
    let countdown = if approved {
        String::new()
    } else {
        match auto_accept_remaining {
            Some(0) if !ready => "\nAuto-accept pending: waiting for preparation to finish.".into(),
            Some(0) => "\nAuto-accepting now.".into(),
            Some(seconds) => format!("\nAuto-accept in {seconds}s. Esc/q: cancel."),
            None => String::new(),
        }
    };
    format!("PONG - JOIN GAME\n\n{controls}{countdown}\n\n{review}\n\n{status}")
}

#[derive(Clone, Copy)]
struct ReviewCountdown {
    entered: Instant,
    seconds: u64,
}
impl ReviewCountdown {
    fn remaining(self, now: Instant) -> Option<u64> {
        (self.seconds != 0).then(|| self.seconds.saturating_sub(now.saturating_duration_since(self.entered).as_secs()))
    }
    fn approves(self, now: Instant, ready: bool, cancelled: bool) -> bool {
        ready && !cancelled && self.remaining(now) == Some(0)
    }
}

/// Escape cancels the leave prompt; a fresh Enter confirms leaving.
pub fn leave_match_decision(key: PromptKey) -> Option<bool> {
    match key {
        PromptKey::Enter => Some(true),
        PromptKey::Back | PromptKey::Character('q' | 'Q') => Some(false),
        _ => None,
    }
}
fn finish_leave_request(leave_prompt: &mut bool, active_match: bool, finished_match: bool) -> bool {
    !active_match && std::mem::take(leave_prompt) && finished_match
}

#[cfg(test)]
mod leave_match_tests {
    use super::*;
    #[test]
    fn escape_waiting_for_confirmation_exits_when_the_result_is_accepted() {
        let mut leave_prompt = true;
        assert!(!finish_leave_request(&mut leave_prompt, true, false));
        assert!(leave_prompt, "a live match still requires confirmation");
        assert!(finish_leave_request(&mut leave_prompt, false, true));
        assert!(!finish_leave_request(&mut leave_prompt, false, true), "consume the request once");

        leave_prompt = true;
        assert!(!finish_leave_request(&mut leave_prompt, false, false), "a missing or rolled-back game is not a result");
        assert!(!leave_prompt);
    }

    #[test]
    fn only_fresh_enter_confirms_leaving() {
        assert_eq!(leave_match_decision(PromptKey::Enter), Some(true));
        assert_eq!(leave_match_decision(PromptKey::Back), Some(false));
        assert_eq!(leave_match_decision(PromptKey::Character('q')), Some(false));
        for key in [PromptKey::Exit, PromptKey::Character('w'), PromptKey::Backspace] {
            assert_eq!(leave_match_decision(key), None);
        }
    }
}

/// Setup owns the sole terminal reader until gameplay takes over. A back
/// request can cancel read-only setup work; never cancel an RPC submission here.
pub struct Setup {
    back: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    status: Arc<Mutex<String>>,
    worker: Option<JoinHandle<()>>,
    approved: Arc<AtomicBool>,
    confirming: Arc<AtomicBool>,
    review: bool,
}
impl Setup {
    pub fn new(enabled: bool) -> Result<Self> {
        Self::start(enabled, false, None, None)
    }
    pub fn queue_check(enabled: bool) -> Result<Self> {
        Self::start(enabled, true, None, None)
    }
    pub fn verified_rematch(enabled: bool) -> Result<Self> {
        Self::start(enabled, true, None, None)
    }
    pub fn transfer() -> Result<Self> {
        Self::start(true, true, None, None)
    }
    pub fn join_review(enabled: bool, review: String, entered: Instant) -> Result<Self> {
        let countdown = enabled.then(|| ReviewCountdown { entered, seconds: auto_accept_seconds() });
        Self::start(enabled, false, Some(review), countdown)
    }
    fn start(enabled: bool, transfer: bool, review: Option<String>, countdown: Option<ReviewCountdown>) -> Result<Self> {
        let back = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let status = Arc::new(Mutex::new(String::from("Connecting and preparing your game. Esc/q: main menu.")));
        let approved = Arc::new(AtomicBool::new(false));
        let confirming = Arc::new(AtomicBool::new(false));
        let mut setup = Self {
            back: back.clone(),
            stop: stop.clone(),
            status: status.clone(),
            worker: None,
            approved: approved.clone(),
            confirming: confirming.clone(),
            review: review.is_some(),
        };
        if !enabled && let Some(review) = &review {
            eprintln!("{review}");
        }
        if enabled {
            let terminal = Terminal::new()?;
            if review.is_some() {
                terminal.begin_prompt()?;
            }
            setup.worker = Some(std::thread::spawn(move || {
                let mut confirmation_ready = false;
                while !stop.load(Ordering::Relaxed) {
                    if review.is_some() {
                        let just_armed = !confirmation_ready && confirming.load(Ordering::Acquire);
                        if just_armed {
                            // Discard Enter events queued before the transaction was ready.
                            match terminal.commands() {
                                Ok(commands) if commands.iter().any(|command| command == "q") => back.store(true, Ordering::Relaxed),
                                Err(_) => {
                                    back.store(true, Ordering::Relaxed);
                                    break;
                                }
                                _ => {}
                            }
                            if terminal.begin_prompt().is_err() {
                                back.store(true, Ordering::Relaxed);
                                break;
                            }
                            confirmation_ready = true;
                        }
                        if !just_armed {
                            match terminal.prompt_key(Duration::ZERO) {
                                Ok(Some(key)) => match review_decision(key, confirmation_ready) {
                                    Some(true) => approved.store(true, Ordering::Relaxed),
                                    Some(false) => back.store(true, Ordering::Relaxed),
                                    _ => {}
                                },
                                Err(_) => {
                                    back.store(true, Ordering::Relaxed);
                                    break;
                                }
                                _ => {}
                            }
                        }
                    } else {
                        match terminal.commands() {
                            Ok(commands) if commands.iter().any(|command| command == "q") => back.store(true, Ordering::Relaxed),
                            Err(_) => {
                                back.store(true, Ordering::Relaxed);
                                break;
                            }
                            _ => {}
                        }
                    }
                    // Read cancellation first, including keys drained when confirmation
                    // becomes ready. Expiry never bypasses preparation or sends twice.
                    let now = Instant::now();
                    if countdown.is_some_and(|timer| timer.approves(now, confirmation_ready, back.load(Ordering::Relaxed))) {
                        approved.store(true, Ordering::Relaxed);
                    }
                    let status = if back.load(Ordering::Relaxed) {
                        String::from("Returning to menu; only an already-authorized submission may need to finish...")
                    } else {
                        status.lock().unwrap_or_else(|e| e.into_inner()).clone()
                    };
                    let frame = if let Some(review) = &review {
                        review_frame(
                            review,
                            &status,
                            approved.load(Ordering::Relaxed),
                            confirmation_ready,
                            countdown.and_then(|timer| timer.remaining(now)),
                        )
                    } else {
                        format!("PONG\n\n{status}")
                    };
                    let width = crossterm::terminal::size().map(|(w, _)| w.saturating_sub(1) as usize).unwrap_or(79);
                    let frame = wrap_rematch_frame(&frame, width);
                    if terminal.draw_with_panels(&frame, None, None).is_err() {
                        back.store(true, Ordering::Relaxed);
                        break;
                    }
                    std::thread::park_timeout(Duration::from_millis(33));
                }
                // Include cancellation keys queued while the final frame was
                // being drawn before handing the terminal back to submission.
                if review.is_some() || transfer {
                    match terminal.commands() {
                        Ok(commands) if commands.iter().any(|command| command == "q") => back.store(true, Ordering::Relaxed),
                        Err(_) => back.store(true, Ordering::Relaxed),
                        _ => {}
                    }
                }
            }));
        }
        Ok(setup)
    }
    /// Call after preparation and before authorizing or submitting any transaction.
    pub async fn confirm(&self) -> Result<bool> {
        if !self.review || self.cancelled() {
            return Ok(false);
        }
        self.confirming.store(true, Ordering::Release);
        if self.worker.is_none() && !self.approved.load(Ordering::Relaxed) {
            eprintln!("Preparation complete. Enter a fresh blank line to approve; q/EOF cancels.");
            let accepted = tokio::task::spawn_blocking(|| -> std::io::Result<bool> {
                let mut line = String::new();
                std::io::stdin().read_line(&mut line)?;
                Ok(review_line(&line))
            })
            .await??;
            if accepted {
                self.approved.store(true, Ordering::Relaxed);
            } else {
                self.back.store(true, Ordering::Relaxed);
            }
        }
        loop {
            if self.cancelled() {
                return Ok(false);
            }
            if self.approved.load(Ordering::Relaxed) {
                return Ok(true);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
    pub fn cancelled(&self) -> bool {
        self.back.load(Ordering::Relaxed)
    }
    pub fn finish(mut self) -> bool {
        self.stop_worker();
        self.cancelled()
    }
    fn stop_worker(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            worker.thread().unpark();
            let _ = worker.join();
        }
    }
    /// Only wrap cancellable reads/preparation, never required writes/submits.
    pub async fn read<T>(&self, future: impl std::future::Future<Output = T>) -> Option<T> {
        tokio::pin!(future);
        loop {
            if self.cancelled() {
                return None;
            }
            tokio::select! {
                result = &mut future => return Some(result),
                _ = tokio::time::sleep(Duration::from_millis(25)) => {}
            }
        }
    }
    pub fn set_status(&self, message: &str) {
        let mut status = self.status.lock().unwrap_or_else(|e| e.into_inner());
        if *status != message {
            *status = message.to_string();
            if let Some(worker) = &self.worker {
                worker.thread().unpark();
            }
        }
    }
}
#[cfg(test)]
mod join_auto_accept_tests {
    use super::*;
    #[test]
    fn zero_never_approves_and_deadline_starts_at_initial_code_approval() {
        let entered = Instant::now();
        let off = ReviewCountdown { entered, seconds: 0 };
        assert_eq!(off.remaining(entered + Duration::from_secs(100)), None);
        assert!(!off.approves(entered + Duration::from_secs(100), true, false));
        let timer = ReviewCountdown { entered, seconds: 5 };
        assert_eq!(timer.remaining(entered), Some(5));
        assert_eq!(timer.remaining(entered + Duration::from_millis(2999)), Some(3));
        assert!(!timer.approves(entered + Duration::from_millis(4999), true, false));
        assert!(timer.approves(entered + Duration::from_secs(5), true, false));
        let next = ReviewCountdown { entered: entered + Duration::from_secs(10), seconds: 5 };
        assert_eq!(next.remaining(entered + Duration::from_secs(10)), Some(5));
    }
    #[test]
    fn expiry_waits_for_preparation_and_cancellation_wins() {
        let entered = Instant::now();
        let timer = ReviewCountdown { entered, seconds: 1 };
        let now = entered + Duration::from_secs(3);
        assert_eq!(timer.remaining(now), Some(0));
        assert!(!timer.approves(now, false, false));
        assert!(!timer.approves(now, true, true));
        assert!(timer.approves(now, true, false));
        assert_eq!(review_decision(PromptKey::Enter, true), Some(true));
        assert_eq!(review_decision(PromptKey::Back, true), Some(false));
    }
    #[test]
    fn frames_show_countdown_and_preparation_wait_without_changing_manual_mode() {
        let preparing = review_frame("terms", "fee", false, false, Some(2));
        assert!(preparing.contains("Auto-accept in 2s"));
        let expired = review_frame("terms", "fee", false, false, Some(0));
        assert!(expired.contains("waiting for preparation to finish"));
        assert!(!expired.contains("Auto-accepting now"));
        let ready = review_frame("terms", "fee", false, true, Some(1));
        assert!(ready.contains("Enter: join now and lock the shown stake") && ready.contains("Auto-accept in 1s"));
        let manual = review_frame("terms", "fee", false, true, None);
        assert!(manual.contains("Enter: join and lock the shown stake") && !manual.contains("Auto-accept"));
        let confirmed = review_frame("terms", "fee", true, true, Some(0));
        assert!(confirmed.contains("JOIN CONFIRMED") && !confirmed.contains("PRESS ENTER") && !confirmed.contains("Auto-accept"));
    }
}
#[cfg(test)]
mod setup_cancel_tests {
    use super::*;
    #[tokio::test]
    async fn escape_cancels_stalled_read_without_waiting_for_recovery() {
        let setup = Setup::new(false).unwrap();
        let back = setup.back.clone();
        tokio::spawn(async move {
            tokio::task::yield_now().await;
            back.store(true, Ordering::Relaxed);
        });
        let started = Instant::now();
        assert!(tokio::time::timeout(Duration::from_secs(1), setup.read(std::future::pending::<()>())).await.unwrap().is_none());
        assert!(started.elapsed() < Duration::from_secs(1));
    }
}
impl Drop for Setup {
    fn drop(&mut self) {
        self.stop_worker();
    }
}

/// Each event gets one wall-clock presentation window, independent of cache
/// refreshes, playback buffering, subsequent events and optional dismissal.
#[derive(Default)]
struct ReorgNotices {
    seen: std::collections::HashSet<String>,
    since: Option<Instant>,
    text: String,
    big: bool,
}
impl ReorgNotices {
    fn observe(&mut self, event: Option<&ReorgEvent>, now: Instant) {
        let Some(event) = event.filter(|event| event.affects_game()) else { return };
        if self.seen.insert(event.id.clone()) {
            self.since = Some(now);
            self.text = event.notice();
            self.big = event.is_big_game_rollback();
        }
    }
    fn visible(&self, now: Instant) -> Option<(&str, bool)> {
        self.since
            .filter(|since| now.saturating_duration_since(*since) < Duration::from_secs(2))
            .map(|_| (self.text.as_str(), self.big))
    }
    fn dismiss(&mut self) {
        self.since = None;
    }
}

#[derive(Default)]
struct RewindNotice {
    active: Option<(u64, Instant)>,
}
impl RewindNotice {
    fn start(&mut self, previous_daa: u64, now: Instant) {
        let previous_daa = self.active.map_or(previous_daa, |(target, _)| target.max(previous_daa));
        self.active = Some((previous_daa, now));
    }

    fn visible(&mut self, visible_daa: u64, live: bool, now: Instant) -> Option<&'static str> {
        let (previous_daa, since) = self.active?;
        if !live || visible_daa < previous_daa {
            Some("GAME REWIND - catching up")
        } else if now.saturating_duration_since(since) < Duration::from_secs(2) {
            Some("GAME REWIND - timeline corrected")
        } else {
            self.active = None;
            None
        }
    }
}

/// A presentation timer, never a sleep: input, RPC and settlement keep running.
#[derive(Default)]
pub struct FinalBoard {
    court: Option<String>,
    since: Option<Instant>,
}
impl FinalBoard {
    pub fn show(&mut self, court: Option<String>, finished: bool, now: Instant) -> Option<&str> {
        if let Some(court) = court {
            self.court = Some(court);
        }
        if !finished {
            self.since = None;
            return self.court.as_deref();
        }
        let since = *self.since.get_or_insert(now);
        (now.saturating_duration_since(since) < FINAL_BOARD_HOLD).then_some(self.court.as_deref()).flatten()
    }

    fn clear(&mut self) {
        self.court = None;
        self.since = None;
    }
}

#[derive(Clone, Copy)]
pub struct ClockSample {
    pub epoch: u64,
    pub source: u64,
    pub daa: u64,
    pub observed: Instant,
}

#[derive(Clone)]
pub struct Spending {
    pub paid: u128,
    pub pending: u64,
    pub complete: bool,
}

/// `local_side` identifies the player independently of the title or fee history.
/// Pass `None` for an observer.
pub fn completed_frame(
    result: &Finish,
    local_side: Option<i64>,
    title: &str,
    status: &str,
    spending: Option<&Spending>,
    unit: &str,
) -> String {
    let local_side = local_side.filter(|&side| matches!(side, 0 | 1));
    let fees = match (local_side, spending) {
        (Some(_), Some(s)) => format!(
            "{}: {} {unit}\nPending fees (not spent yet): {} {unit}",
            if s.complete { "Your game network fees paid" } else { "Known game fees paid (partial history)" },
            coins(s.paid),
            coins(s.pending as u128)
        ),
        (Some(_), None) => "Your network fee total is unavailable".to_string(),
        (None, _) => "Observer: no personal fee total".to_string(),
    };
    let report = ascii::completed_for_side(
        result,
        local_side,
        title,
        status,
        "Game fees exclude stakes and reusable queue creation.\nEsc: main menu.",
    );
    let (outcome, body) = report.split_once('\n').expect("completed frame has an outcome and a body");
    format!("{outcome}\n{fees}\n{body}")
}

pub(crate) struct GameHint {
    pub section: &'static str,
    pub title: &'static str,
    pub detail: &'static str,
    pub location: &'static str,
    tip: &'static str,
}

pub(crate) const GAME_HINTS: &[GameHint] = &[
    GameHint {
        section: "WALLET",
        title: "The wallet file password controls unlocking",
        detail: "Set an optional password when creating or importing a wallet. It protects the saved file and leaves the game address the same. Password and recovery inputs are visible as you type. Press F2 or Alt+H to hide or show them.",
        location: "Startup → Create a wallet or Import wallet",
        tip: "F2 or Alt+H hides or shows wallet input.",
    },
    GameHint {
        section: "WALLET",
        title: "The 25th word changes the wallet",
        detail: "The optional BIP39 passphrase is entered separately from the 24 recovery words. Use the original passphrase exactly, including spaces. Pong creates wallets with none. Compare the game address with the original wallet’s first receiving address before saving.",
        location: "Startup → Import wallet",
        tip: "Leave the BIP39 passphrase blank for a wallet created in Pong.",
    },
    GameHint {
        section: "WALLET",
        title: "Find the recovery details for your wallet",
        detail: "Reveal the recovery phrase to see the 24 words and whether a BIP39 passphrase is set. A released single-key wallet has no recovery phrase, so keep a backup of its wallet file.",
        location: "Wallet → Show recovery phrase",
        tip: "Find your recovery words and BIP39 passphrase in Wallet.",
    },
    GameHint {
        section: "WALLET",
        title: "Your unused queue balance carries over",
        detail: "A payout settles the wager. Your unused queue balance can fund another match once settlement finishes. Total balance includes reusable queues. Game funds shows spendable coins at your game address, and reusable queue funds are listed separately.",
        location: "Wallet → Reusable queues",
        tip: "Unused queue funds carry over after settlement.",
    },
    GameHint {
        section: "WALLET",
        title: "Withdraw excess funds and keep the queue",
        detail: "Open an idle set and withdraw the amount above its protected buffer. Close the idle set if you want the remaining balance back in your wallet and do not plan to reuse it.",
        location: "Wallet → Reusable queues",
        tip: "Withdraw unused queue funds without closing the set.",
    },
    GameHint {
        section: "WALLET",
        title: "Choose what consolidation spends",
        detail: "Consolidate to move funds from discovered receive and change addresses to your game address. You can also include idle queues, which closes those sets and returns their balances. Active and reserved sets are excluded.",
        location: "Wallet → Consolidate available wallet coins",
        tip: "Including idle queues in consolidation closes them.",
    },
    GameHint {
        section: "WALLET",
        title: "Raise the fee allowance when a match needs it",
        detail: "If a game has used up its fee allowance, Game status shows what has been paid and what has been authorized. Increase the allowance there to let the client authorize further game transactions.",
        location: "Wallet → Game status / fee budget",
        tip: "You can raise an exhausted match fee allowance.",
    },
    GameHint {
        section: "ADVANCED",
        title: "Review every wager before joining",
        detail: "Set Invitation auto-accept to 0 if you want to approve every join manually. The default starts a five-second countdown after you submit the game code. Review the wager and fee before it expires.",
        location: "Advanced settings → Invitation auto-accept",
        tip: "Set invitation auto-accept to 0 for manual approval.",
    },
    GameHint {
        section: "ADVANCED",
        title: "Tune smoothness separately from move latency",
        detail: "Playback buffering smooths uneven chain updates. A higher base gives the ball animation more room to absorb gaps and adds display delay. Move batching controls how long input can wait before transaction preparation.",
        location: "Advanced settings → Playback buffering",
        tip: "Playback buffering trades display delay for smoothness.",
    },
    GameHint {
        section: "ADVANCED",
        title: "More broadcast nodes still send one transaction",
        detail: "Broadcasting to several nodes sends the same signed transaction through different routes. This can improve the odds of a quick submission without multiplying on-chain fees. Choose 1 to use just the primary node.",
        location: "Advanced settings → Transaction broadcast nodes",
        tip: "Broadcasting to more nodes does not multiply fees.",
    },
    GameHint {
        section: "ADVANCED",
        title: "Set the reserve for new queues and refills",
        detail: "Queue reserve target sets how much reserve Pong aims for when creating or refilling a set. Funds above the protected floor can cover moves and contacts. Adjust an existing idle set through Reusable queues.",
        location: "Advanced settings → Queue reserve target",
        tip: "Queue reserve target applies to new sets and refills.",
    },
    GameHint {
        section: "MATCH",
        title: "Read the red and blue paddle markers",
        detail: "Red shows where your queued moves are aiming. The playing paddle moves as the chain accepts those steps. A brief blue highlight means a chain reorganization adjusted the paddle position.",
        location: "the paddle legend during a match",
        tip: "Blue means the chain adjusted the paddle position.",
    },
    GameHint {
        section: "MATCH",
        title: "Hold for long moves and tap for precision",
        detail: "Hold a direction with batching on to group repeated steps into fewer paid transactions and leave room in the movement lanes. Tap for small adjustments. With batching off, each step can cost a separate fee, and rapid taps can add up quickly. Holding a key in batched mode can still cost fees across several batches.",
        location: "Advanced settings → Move batching. Set a nonzero window to use B in a match.",
        tip: "Hold with batching on. Unbatched taps can get costly.",
    },
    GameHint {
        section: "MATCH",
        title: "Leaving the court keeps the match active",
        detail: "Returning to the menu leaves the wager in play and the response timer running. Check its progress under Game status. Pong still handles timeout and settlement automatically while the wallet stays open.",
        location: "Wallet → Game status / fee budget",
        tip: "The response timer keeps running after you leave.",
    },
    GameHint {
        section: "WALLET",
        title: "Keep the wallet file and its password",
        detail: "The game address and public key let you identify the wallet. To spend or recover funds on another device, back up the wallet file itself and keep its password if you set one.",
        location: "the wallet creation receipt",
        tip: "Back up the wallet file itself, not just its address.",
    },
];

static NEXT_COMPLETION_HINT: AtomicU64 = AtomicU64::new(0);

fn completion_tip(first_hint: u64, elapsed: Duration) -> &'static str {
    GAME_HINTS[(first_hint.wrapping_add(elapsed.as_secs() / 8) % GAME_HINTS.len() as u64) as usize].tip
}

const BLUE_PADDLE_LEGEND: &str = "Blue: paddle adjusted";

fn paddle_legend(debug: bool, pending: usize) -> String {
    let mut legend = format!("White: play | {BLUE_PADDLE_LEGEND} | Red: target");
    if debug {
        if pending > 0 {
            legend.push_str(&format!(" ({pending})"));
        }
        legend.push_str(" | Gray: accepted");
    }
    legend
}

#[cfg(test)]
#[test]
fn paddle_legend_explains_blue_in_normal_and_debug_views() {
    for (debug, pending) in [(false, 0), (false, 2), (true, 2)] {
        let legend = paddle_legend(debug, pending);
        assert!(legend.contains("Blue: paddle adjusted"));
        assert!(legend.contains("Red: target"));
    }
}

fn batching_header(window: Duration, can_toggle: bool) -> String {
    if !can_toggle {
        "BATCH OFF".into()
    } else if window.is_zero() {
        "BATCH OFF · B: enable".into()
    } else {
        format!("BATCH ON · {} ms · B: toggle", window.as_millis())
    }
}

#[cfg(test)]
#[test]
fn batching_header_keeps_mode_visible_in_short_courts() {
    use crate::terminal::{RowStyle, ScreenFrame};

    let court = ["PONG", "SCORE", "", "+----------------------------------+"]
        .into_iter()
        .chain(std::iter::repeat_n("|                                  |", 16))
        .chain(["+----------------------------------+", "Controls", "Metrics", "Status"])
        .collect::<Vec<_>>()
        .join("\n");
    for (window, can_toggle, expected) in [
        (Duration::ZERO, false, "BATCH OFF"),
        (Duration::ZERO, true, "BATCH OFF · B: enable"),
        (Duration::from_millis(80), true, "BATCH ON · 80 ms · B: toggle"),
    ] {
        let header = batching_header(window, can_toggle);
        assert_eq!(header, expected);
        let frame = format!("{header} | {court}");
        let screen = ScreenFrame::compose(&frame, Some("ACCEPTED MOVE\ntxid"), None, (80, 23));
        assert_eq!(screen.rows[0].style, RowStyle::Heading);
        assert!(screen.rows[0].text.contains(expected));
        assert!(screen.rows.iter().any(|row| row.text.trim() == "txid"));
    }
}

fn receipt_with_tip(frame: &str, first_hint: u64, elapsed: Duration) -> String {
    let (outcome, details) = frame.split_once('\n').unwrap_or((frame, ""));
    format!("{outcome}\nTip · {}\n{details}", completion_tip(first_hint, elapsed))
}

#[cfg(test)]
#[test]
fn completion_tips_rotate_and_stay_above_the_rematch_footer() {
    use crate::terminal::{RowStyle, ScreenFrame};

    let tip = |seconds| completion_tip(0, Duration::from_secs(seconds));
    assert_eq!(completion_tip(1, Duration::ZERO), tip(8));
    assert_eq!(tip(0), tip(7));
    for (i, hint) in GAME_HINTS.iter().enumerate() {
        assert_eq!(tip(i as u64 * 8), hint.tip);
    }
    assert_eq!(tip(GAME_HINTS.len() as u64 * 8), tip(0));

    let receipt = "You won!\nFinal score: LEFT 6 — RIGHT 4\nNetwork fees paid\nPayout accepted\n------------------------------\nREMATCH\nEsc: main menu";
    for height in [10, 20, 25] {
        let frame = ScreenFrame::compose(
            &receipt_with_tip(receipt, 0, Duration::ZERO),
            Some("ACCEPTED PAYOUT\nexample-txid"),
            Some("Chain reorganization"),
            (64, height),
        );
        assert_eq!(frame.rows[1].style, RowStyle::Tip);
        assert!(frame.rows[1].text.contains(tip(0)));
        assert!(frame.rows.iter().any(|row| row.text.starts_with("REMATCH")));
        assert_eq!(frame.rows[usize::from(height) - 2].text.trim_end(), "example-txid");
    }
}

/// Keep personal fees above the court, independent of hit/countdown notices.
pub fn live_fee_header(frame: &str, spending: Option<&Spending>, unit: &str) -> String {
    let Some(s) = spending else { return frame.to_owned() };
    let label = if s.complete { "Total fees paid" } else { "Known fees paid" };
    if s.pending == 0 {
        format!("{label}: {} {unit} | {frame}", coins(s.paid))
    } else {
        format!("{label}: {} {unit} | pending {} {unit} | {frame}", coins(s.paid), coins(u128::from(s.pending)))
    }
}

/// Visual time trails observed chain time by a small adaptive reserve. This
/// covers observation jitter, not late validation of movement/flight details;
/// those can still correct the trajectory after it has been displayed.
/// Playback never predicts chain progress or rewinds outside an explicit reset.
pub struct ObservedClock {
    base: u64,
    origin: u64,
    target: u64,
    at: Option<Instant>,
    rate: u64,
    fraction: u128,
    reserve: u64,
    observation_at: Option<Instant>,
    reserve_at: Option<Instant>,
}
impl Default for ObservedClock {
    fn default() -> Self {
        Self::with_base(PLAYBACK_INITIAL_BUFFER_DAA)
    }
}
impl ObservedClock {
    fn with_base(base: u64) -> Self {
        Self {
            base: base.min(PLAYBACK_MAX_BUFFER_DAA),
            origin: 0,
            target: 0,
            at: None,
            rate: 0,
            fraction: 0,
            reserve: 0,
            observation_at: None,
            reserve_at: None,
        }
    }
    pub fn sample(&self, now: Instant) -> u64 {
        self.origin.saturating_add((self.progress(now) / 1000) as u64).min(self.target)
    }
    fn progress(&self, now: Instant) -> u128 {
        let elapsed = self.at.map(|at| now.saturating_duration_since(at).as_nanos()).unwrap_or(0);
        let normal = DAA_PER_SECOND as u128;
        let elapsed_progress = elapsed * normal / 1_000_000;
        let capacity = self.target.saturating_sub(self.origin) as u128 * 1000;
        if (self.rate as u128) < normal {
            return (self.fraction + elapsed * self.rate as u128 / 1_000_000).min(capacity);
        }
        let excess = self.target.saturating_sub(self.origin).saturating_sub(self.reserve) as u128;
        // Spend the speed boost only on excess delay. If updates stop, exhaust
        // that budget and continue at normal speed, capped by observed time.
        let extra_rate = (self.rate as u128).saturating_sub(normal);
        let fast_budget = (excess * 1000).saturating_sub(self.fraction);
        let boost_budget = fast_budget * extra_rate / (self.rate as u128).max(1);
        let boost = (elapsed * extra_rate / 1_000_000).min(boost_budget);
        (self.fraction + elapsed_progress + boost).min(capacity)
    }
    /// Fractional playback time is visual only; never passed to game physics.
    pub fn fractional(&self, now: Instant) -> f64 {
        if self.sample(now) >= self.target {
            return 0.0;
        }
        (self.progress(now) % 1000) as f64 / 1000.0
    }
    fn observed_lag(&self, now: Instant) -> f64 {
        self.target.saturating_sub(self.sample(now)) as f64 - self.fractional(now)
    }
    fn observe(&mut self, now: Instant) {
        let normal = DAA_PER_SECOND as u128;
        let interval = self.observation_at.map(|at| now.saturating_duration_since(at).as_millis()).unwrap_or(0);
        // Only advancing observations count. Cached copies cannot lower the
        // reserve or disguise a stall. A burst at the same instant adds no gap.
        let jitter = interval.saturating_sub(1000 / normal);
        let required = self.base + jitter.div_ceil(1000 / normal).min((PLAYBACK_MAX_BUFFER_DAA - self.base) as u128) as u64;
        if required >= self.reserve {
            self.reserve = required;
            self.reserve_at = Some(now);
        } else if self.reserve_at.is_some_and(|at| now.saturating_duration_since(at) >= Duration::from_millis(500)) {
            // Keep hysteresis, but release excess reserve at two DAA/second.
            // A single stalled RPC must not leave tens of seconds of elevated
            // input/display latency after advancing updates recover. Changing
            // this target only adjusts playback speed; it never steps time.
            self.reserve -= 1;
            self.reserve_at = Some(now);
        }
        self.observation_at = Some(now);
    }
    pub fn update(&mut self, target: u64, minimum: u64, reset: bool, now: Instant) {
        // Same-epoch delayed samples must not undo already observed progress.
        // Epoch/reorg owners explicitly request reset when history changes.
        let target = if reset || self.at.is_none() { target } else { target.max(self.target) };
        if self.at.is_some() && self.target == target && !reset && self.origin >= minimum {
            return;
        }
        let current = self.sample(now);
        let fraction = self.progress(now) % 1000;
        if reset || self.at.is_none() {
            self.reserve = self.base;
            self.observation_at = Some(now);
            self.reserve_at = Some(now);
        } else if target > self.target {
            self.observe(now);
        }
        self.fraction = if reset || self.at.is_none() || current >= self.target || current < minimum { 0 } else { fraction };
        self.origin = if self.at.is_none() || reset {
            target.saturating_sub(self.reserve).max(minimum).min(target)
        } else {
            current.max(minimum).min(target)
        };
        self.target = target;
        self.adjust_rate(true);
        self.at = Some(now);
    }

    fn adjust_rate(&mut self, refill: bool) {
        // Refill a depleted reserve at 0.8x without stepping backward. Catch up
        // at up to 2x, easing to 1x near the reserve; a one-DAA deadband avoids
        // slowing for a fraction of a tick. Explicit replay does not slow down.
        let normal = DAA_PER_SECOND as u64;
        let lag = (self.target.saturating_sub(self.origin) as u128 * 1000).saturating_sub(self.fraction);
        let reserve = self.reserve as u128 * 1000;
        self.rate = if refill && lag + 1000 < reserve {
            normal * 4 / 5
        } else {
            normal + lag.saturating_sub(reserve).div_ceil(2000).min(normal as u128) as u64
        };
    }

    /// Replay a corrected branch from its earliest projectable checkpoint.
    /// This is reserved for a visible gameplay correction, not ordinary
    /// acceptance retiming.
    fn rewind(&mut self, target: u64, minimum: u64, now: Instant) {
        self.update(target, minimum, true, now);
        self.origin = minimum.min(target);
        self.adjust_rate(false);
    }

    /// A lower tip may still be ahead of buffered playback. Preserve visible
    /// time and reserve unless playback has actually passed the corrected tip.
    fn correct_tip(&mut self, target: u64, minimum: u64, now: Instant) {
        let current = self.sample(now);
        let fraction = self.progress(now) % 1000;
        self.origin = current.max(minimum).min(target);
        self.target = target;
        self.fraction = if self.origin == current && current < target { fraction } else { 0 };
        self.adjust_rate(true);
        self.at = Some(now);
    }
}

/// Retain checkpoints until playback reaches them. Installing a newly accepted
/// Court immediately would force the display forward and defeat buffering.
#[derive(Default)]
pub struct BufferedCourt {
    frames: std::collections::VecDeque<Display>,
}
impl BufferedCourt {
    pub fn push(&mut self, display: Display) {
        if !display.ready {
            return;
        }
        self.frames.push_back(display);
        // Bounded presentation history, not a recoverable match/session.
        while self.frames.len() > 256 {
            self.frames.pop_front();
        }
    }
    pub fn minimum(&self) -> u64 {
        self.frames.front().map(Self::starts_at).unwrap_or(0)
    }
    fn starts_at(display: &Display) -> u64 {
        match &display.stage {
            Stage::Live(s) if s.court.state.started => {
                s.court.state.clock.max(s.players[0].state.through).max(s.players[1].state.through).max(0) as u64
            }
            Stage::Live(s) => s.court.utxo.block_daa_score,
            Stage::Collecting(s) => s.collector.state.finish.end_daa.max(0) as u64,
            Stage::Reclaimed(f) => f.end_daa.max(0) as u64,
            _ => 0,
        }
    }
    pub fn drawing(&mut self, daa: u64) -> Option<&Display> {
        while self.frames.len() > 1 && Self::starts_at(&self.frames[1]) <= daa {
            self.frames.pop_front();
        }
        self.frames.front()
    }
    fn discard_unshown(&mut self, daa: u64) {
        self.drawing(daa);
        self.frames.truncate(1);
    }
}

#[cfg(test)]
mod playback_latency_tests {
    use super::*;

    fn coordinate(clock: &ObservedClock, now: Instant) -> f64 {
        clock.sample(now) as f64 + clock.fractional(now)
    }

    #[test]
    fn opening_clock_uses_base_buffer_after_a_lobby_stall() {
        let now = Instant::now();
        let mut clock = ObservedClock::with_base(2);
        clock.update(100, 0, false, now);
        clock.update(110, 0, false, now + Duration::from_secs(1));
        assert!(clock.reserve > 2);

        let start = now + Duration::from_secs(2);
        clock.update(121, 118, true, start);
        assert_eq!(clock.reserve, 2);
        assert_eq!(clock.sample(start), 119);
        assert!(clock.sample(start + Duration::from_millis(200)) > 119);
    }

    fn display(daa: u64, now: Instant) -> Display {
        Display {
            stage: Stage::Reclaimed(Finish {
                stake_per_player: 0,
                win_score: 3,
                left_score: 3,
                right_score: 0,
                winner: 0,
                end_daa: daa as i64,
            }),
            daa,
            ready: true,
            observed: now,
            clock_epoch: 3,
            pending: 1,
            payout_submitted: false,
            accepted_previews: vec![],
            queued: 1,
            spending: None,
            reorgs: 0,
            status: String::new(),
            last_reorg: None,
            recent_transactions: Default::default(),
            settlement_hint: None,
            lobby_hint: None,
            contact_deadline: None,
            contact_status: None,
        }
    }

    #[test]
    fn reorg_score_delta_marks_a_goal_reversal() {
        let now = Instant::now();
        let before = display(100, now);
        let mut after = before.clone();
        if let Stage::Reclaimed(result) = &mut after.stage {
            result.left_score = 2;
            result.winner = 1;
        }
        let drawn = DrawnGame::finished(100, &rematch_result(&before.stage).unwrap());
        let delta = reorg_visual_delta(&drawn, &after);
        assert!(delta.score_changed);
        assert_eq!(delta.score, -1);
    }

    #[test]
    fn a_result_ahead_of_the_drawn_frame_does_not_announce_a_goal() {
        let now = Instant::now();
        let mut world = World::opening(vec![1; 32], vec![2; 32]);
        let drawn = DrawnGame::live(99, &world);
        let corrected = display(100, now);
        assert!(!reorg_visual_delta(&drawn, &corrected).score_changed);
        world.left_score = 3;
        assert!(!reorg_visual_delta(&DrawnGame::live(100, &world), &corrected).score_changed);
    }

    #[test]
    fn correction_discards_future_frames_from_the_old_branch() {
        let now = Instant::now();
        let mut playback = BufferedCourt::default();
        playback.push(display(100, now));
        playback.push(display(105, now));
        playback.discard_unshown(101);
        playback.push(display(110, now));
        assert_eq!(playback.drawing(105).unwrap().daa, 100);
        assert_eq!(playback.drawing(110).unwrap().daa, 110);
    }

    #[test]
    fn settlement_outcome_ignores_reaccepted_timing() {
        let now = Instant::now();
        let before = display(100, now);
        let mut after = before.clone();
        after.daa = 98;
        if let Stage::Reclaimed(result) = &mut after.stage {
            result.end_daa = 97;
        }
        assert!(same_game_outcome(&before, &after));
        assert_eq!(settlement_rank(&before.stage), Some(2));
    }

    #[test]
    fn corrected_gameplay_replays_from_its_checkpoint() {
        let now = Instant::now();
        let mut clock = ObservedClock::with_base(5);
        clock.update(140, 0, false, now);
        clock.rewind(130, 105, now + Duration::from_secs(1));
        assert_eq!(clock.sample(now + Duration::from_secs(1)), 105);
        assert_eq!(clock.target, 130);
        assert_eq!(clock.rate, DAA_PER_SECOND as u64 * 2);
    }

    #[test]
    fn lower_virtual_tip_rewinds_only_to_that_tip() {
        let now = Instant::now();
        let mut clock = ObservedClock::with_base(5);
        clock.update(140, 0, false, now);
        clock.correct_tip(130, 100, now + Duration::from_secs(1));
        assert_eq!(clock.sample(now + Duration::from_secs(1)), 130);
        assert_eq!(clock.rate, DAA_PER_SECOND as u64 * 4 / 5);
    }

    #[test]
    fn buffered_tip_correction_preserves_fraction_and_adaptive_reserve() {
        let now = Instant::now();
        let mut clock = ObservedClock::with_base(5);
        clock.update(110, 0, false, now);
        clock.reserve = 9;
        let at = now + Duration::from_millis(150);
        let visible = clock.sample(at);
        let fraction = clock.fractional(at);
        clock.correct_tip(109, 0, at);
        assert_eq!(clock.sample(at), visible);
        assert_eq!(clock.fractional(at), fraction);
        assert_eq!(clock.reserve, 9);
        assert_eq!(clock.target, 109);
        assert!((visible..=109).contains(&clock.sample(at + Duration::from_secs(1))));
    }

    #[test]
    fn only_new_observations_from_the_same_node_prove_virtual_rewind() {
        let now = Instant::now();
        let before = ClockSample { epoch: 3, source: 1, daa: 100, observed: now };
        let lower = ClockSample { daa: 99, ..before };
        assert!(!virtual_daa_rewound(Some(before), lower));
        let later = ClockSample { observed: now + Duration::from_millis(100), ..lower };
        assert!(!virtual_daa_rewound(Some(before), ClockSample { source: 2, ..later }));
        assert!(virtual_daa_rewound(Some(before), later));
    }

    #[test]
    fn opening_seed_correction_replays_only_after_launch() {
        let mut before = World::opening(vec![1; 32], vec![2; 32]);
        before.launch_epoch = 100;
        let mut after = before.clone();
        after.launch_epoch = (101..150)
            .find(|&daa| serve_choice(100, 0, &before.left, &before.right) != serve_choice(daa, 0, &before.left, &before.right))
            .unwrap();
        assert!(!opening_needs_replay(&before, &after, 99));
        assert!(opening_needs_replay(&before, &after, 100));
        assert!(!opening_needs_replay(&after, &before, 100), "the earlier corrected launch was never shown");
        assert!(!opening_needs_replay(&before, &before, 150));
    }

    #[test]
    fn steady_observations_keep_half_second_lag_and_normal_speed() {
        let now = Instant::now();
        let mut clock = ObservedClock::with_base(5);
        clock.update(100, 0, false, now);
        assert_eq!(clock.sample(now), 95);
        for tick in 1..=500 {
            let at = now + Duration::from_millis(tick * 100);
            let before = coordinate(&clock, at);
            clock.update(100 + tick, 0, false, at);
            assert_eq!(coordinate(&clock, at), before);
            assert_eq!(clock.sample(at), 95 + tick);
            assert_eq!(clock.reserve, 5);
            assert_eq!(clock.rate, 10);
            assert!((coordinate(&clock, at + Duration::from_millis(50)) - before - 0.5).abs() < 0.001);
        }
    }

    #[test]
    fn configurable_base_adapts_up_to_fixed_max_and_resets() {
        let now = Instant::now();
        let mut default_clock = ObservedClock::default();
        default_clock.update(100, 0, false, now);
        assert_eq!(default_clock.reserve, 2);
        assert_eq!(default_clock.sample(now), 98);
        for base in [0, 2, 3, 15] {
            let mut clock = ObservedClock::with_base(base);
            clock.update(100, 0, false, now);
            assert_eq!(clock.sample(now), 100 - base);
            clock.update(105, 0, false, now + Duration::from_millis(500));
            assert_eq!(clock.reserve, (base + 4).min(15));
            clock.update(200, 0, false, now + Duration::from_secs(10));
            assert_eq!(clock.reserve, 15);
            clock.update(300, 0, true, now + Duration::from_secs(11));
            assert_eq!(clock.reserve, base);
        }
    }

    #[test]
    fn displayed_lag_tracks_actual_playback_not_the_reserve() {
        let now = Instant::now();
        let mut clock = ObservedClock::with_base(2);
        clock.update(100, 0, false, now);
        assert_eq!(clock.observed_lag(now), 2.0);
        assert!((clock.observed_lag(now + Duration::from_millis(50)) - 1.5).abs() < 0.001);
        assert_eq!(clock.observed_lag(now + Duration::from_secs(1)), 0.0);
        assert_eq!(clock.reserve, 2);
        clock.update(110, 0, false, now + Duration::from_secs(1));
        assert_eq!(clock.observed_lag(now + Duration::from_secs(1)), 10.0);
    }

    #[test]
    fn jitter_raises_reserve_and_stable_samples_lower_it_with_hysteresis() {
        let now = Instant::now();
        let mut clock = ObservedClock::with_base(5);
        clock.update(100, 0, false, now);
        let gap = now + Duration::from_millis(500);
        let before = coordinate(&clock, gap);
        clock.update(105, 0, false, gap);
        assert_eq!(coordinate(&clock, gap), before);
        assert_eq!(clock.reserve, 9, "400 ms excess observation gap adds four DAA");
        assert_eq!(clock.rate, 8, "refill by slowing, never by rewinding");
        let mut previous = before;
        for tick in 1..=100 {
            let at = gap + Duration::from_millis(tick * 100);
            let current = coordinate(&clock, at);
            assert!(current >= previous && current - previous <= 2.001);
            clock.update(105 + tick, 0, false, at);
            assert_eq!(coordinate(&clock, at), current);
            assert!(current <= (105 + tick) as f64);
            assert_eq!(clock.reserve, 9_u64.saturating_sub(tick / 5).max(5));
            previous = current;
        }
        assert!((5.0..=6.0).contains(&(205.0 - previous)));
    }

    #[test]
    fn brief_stall_does_not_leave_sustained_high_render_latency() {
        let now = Instant::now();
        let mut clock = ObservedClock::with_base(2);
        clock.update(100, 0, false, now);
        let recovered = now + Duration::from_secs(1);
        clock.update(110, 0, false, recovered);
        assert_eq!(clock.reserve, 11);
        let mut previous = coordinate(&clock, recovered);
        for tick in 1..=60 {
            let at = recovered + Duration::from_millis(tick * 100);
            let visible = coordinate(&clock, at);
            assert!(
                visible >= previous && visible - previous <= 2.001,
                "latency recovery must remain continuous and within the 2x speed limit"
            );
            clock.update(110 + tick, 0, false, at);
            assert_eq!(coordinate(&clock, at), visible, "reducing reserve must not jump the court");
            previous = visible;
        }
        assert_eq!(clock.reserve, 2, "return to the configured 200 ms reserve promptly");
        assert!(
            clock.observed_lag(recovered + Duration::from_secs(6)) < 4.0,
            "a one-second update gap must not leave half a second of render lag six seconds later"
        );
    }

    #[test]
    fn cached_samples_do_not_hide_stalls_or_drain_the_adaptive_reserve() {
        let now = Instant::now();
        let mut clock = ObservedClock::with_base(5);
        clock.update(100, 0, false, now);
        clock.update(105, 0, false, now + Duration::from_millis(500));
        for tick in 6..=100 {
            clock.update(105, 0, false, now + Duration::from_millis(tick * 100));
        }
        assert_eq!(clock.reserve, 9);
        assert_eq!(clock.sample(now + Duration::from_secs(10)), 105);
        clock.update(200, 0, false, now + Duration::from_secs(10));
        assert_eq!(clock.reserve, PLAYBACK_MAX_BUFFER_DAA);
        assert_eq!(clock.sample(now + Duration::from_secs(10)), 105);
    }

    #[test]
    fn ten_second_stall_recovers_continuously_and_returns_to_small_reserve() {
        let now = Instant::now();
        let mut clock = ObservedClock::with_base(5);
        clock.update(200, 0, false, now);
        let recovered = now + Duration::from_secs(10);
        assert_eq!(coordinate(&clock, recovered), 200.0);
        clock.update(300, 0, false, recovered);
        assert_eq!(coordinate(&clock, recovered), 200.0);
        assert_eq!(clock.reserve, 15);
        let mut previous = 200.0;
        for tick in 1..=300 {
            let at = recovered + Duration::from_millis(tick * 100);
            let current = coordinate(&clock, at);
            assert!(current >= previous && current - previous <= 2.001);
            clock.update(300 + tick, 0, false, at);
            assert_eq!(coordinate(&clock, at), current);
            assert!(current <= (300 + tick) as f64);
            previous = current;
        }
        assert_eq!(clock.reserve, 5);
        assert!((5.0..=6.0).contains(&(600.0 - previous)));
        assert!((coordinate(&clock, recovered + Duration::from_millis(30_100)) - previous - 1.0).abs() < 0.001);
    }

    #[test]
    fn bursts_catch_up_without_jumps_and_exhaust_their_speed_boost() {
        let now = Instant::now();
        let mut clock = ObservedClock::with_base(5);
        clock.update(120, 0, false, now);
        for target in [125, 130, 140] {
            clock.update(target, 0, false, now);
            assert_eq!(coordinate(&clock, now), 115.0);
            assert_eq!(clock.reserve, 5, "same-instant arrivals add no observation gap");
        }
        assert_eq!(coordinate(&clock, now + Duration::from_secs(1)), 135.0);
        assert_eq!(coordinate(&clock, now + Duration::from_millis(1250)), 137.5);
        assert_eq!(coordinate(&clock, now + Duration::from_millis(1500)), 140.0);
        assert_eq!(coordinate(&clock, now + Duration::from_secs(20)), 140.0);
    }

    #[test]
    fn fraction_survives_updates_and_render_polls_without_creating_tip_progress() {
        let now = Instant::now();
        let mut clock = ObservedClock::with_base(5);
        clock.update(100, 0, false, now);
        let at = now + Duration::from_micros(37_500);
        assert!((coordinate(&clock, at) - 95.375).abs() < 0.001);
        let before = coordinate(&clock, at);
        clock.update(101, 0, false, at);
        assert_eq!(coordinate(&clock, at), before);
        for micros in [38_000, 54_667, 71_334, 88_001] {
            let poll = now + Duration::from_micros(micros);
            let before = coordinate(&clock, poll);
            clock.update(101, 0, false, poll);
            assert_eq!(coordinate(&clock, poll), before);
        }
        let stopped = now + Duration::from_secs(20);
        assert_eq!(clock.sample(stopped), 101);
        assert_eq!(clock.fractional(stopped), 0.0);
        clock.update(102, 0, false, stopped);
        assert_eq!(coordinate(&clock, stopped), 101.0, "an exhausted fraction cannot carry into a fresh tip");
    }

    #[test]
    fn delayed_same_epoch_targets_do_not_rewind_but_explicit_resets_do() {
        let now = Instant::now();
        let mut clock = ObservedClock::with_base(5);
        clock.update(100, 0, false, now);
        let later = now + Duration::from_secs(10);
        clock.update(200, 0, false, later);
        assert_eq!(clock.reserve, 15);
        let at = later + Duration::from_millis(25);
        let before = coordinate(&clock, at);
        clock.update(90, 0, false, at);
        assert_eq!(coordinate(&clock, at), before);
        assert_eq!(clock.target, 200);
        clock.update(80, 0, true, at);
        assert_eq!(coordinate(&clock, at), 75.0);
        assert_eq!(clock.reserve, 5);
        clock.update(80, 79, true, at);
        assert_eq!(coordinate(&clock, at), 79.0);
        clock.update(80, 100, false, at);
        assert_eq!(coordinate(&clock, at), 80.0, "a checkpoint minimum cannot invent observed time");
        clock.update(0, 0, true, at);
        assert_eq!(coordinate(&clock, at), 0.0);
        assert_eq!(clock.reserve, 5);
        let mut zero = ObservedClock::with_base(5);
        zero.update(0, 0, false, now);
        assert_eq!(zero.reserve, 5, "zero-valued initial tips still initialize the policy");
    }

    #[test]
    fn clock_following_requires_fresh_validated_snapshot_and_matching_epoch() {
        let now = Instant::now();
        let mut display = display(100, now);
        let mut sample = ClockSample { epoch: 3, source: 1, daa: 101, observed: now };
        assert!(clock_matches(&display, &sample, now));
        assert!(clock_matches(&display, &sample, now + Duration::from_secs(2)));
        assert!(!clock_matches(&display, &sample, now + Duration::from_millis(2001)));
        sample.observed = now + SNAPSHOT_LIFETIME;
        assert!(clock_matches(&display, &sample, now + SNAPSHOT_LIFETIME));
        assert!(!clock_matches(&display, &sample, now + SNAPSHOT_LIFETIME + Duration::from_millis(1)));
        sample.observed = now;
        sample.epoch += 1;
        assert!(!clock_matches(&display, &sample, now));
        sample.epoch = 3;
        sample.daa = 99;
        assert!(clock_matches(&display, &sample, now));
        sample.daa = 101;
        display.ready = false;
        assert!(!clock_matches(&display, &sample, now));
    }

    #[test]
    fn buffered_checkpoints_wait_for_their_time_and_unvalidated_frames_are_ignored() {
        let now = Instant::now();
        let mut playback = BufferedCourt::default();
        playback.push(display(100, now));
        let mut incomplete = display(105, now);
        incomplete.ready = false;
        playback.push(incomplete);
        playback.push(display(110, now));
        assert_eq!(playback.frames.len(), 2);
        assert_eq!(playback.minimum(), 100);
        assert_eq!(playback.drawing(109).unwrap().daa, 100);
        assert_eq!(playback.drawing(110).unwrap().daa, 110);
        assert_eq!(playback.minimum(), 110);
        assert_eq!(playback.drawing(150).unwrap().daa, 110);
    }
}
#[derive(Clone)]
pub struct Movement {
    pub direction: i64,
    pub pressed: Instant,
}

#[derive(Clone)]
struct PreviewInput {
    movement: Movement,
    batch_window: Duration,
    transaction: Option<kaspa_consensus_core::Hash>,
    issued: bool,
    issued_batch: Option<kaspa_consensus_core::Hash>,
}

#[derive(Clone)]
pub struct InputPreview {
    inputs: std::collections::VecDeque<PreviewInput>,
    configured_window: Duration,
    next_window: Duration,
}
impl Default for InputPreview {
    fn default() -> Self {
        Self::with_window(MOVEMENT_BATCH_WINDOW)
    }
}
impl InputPreview {
    fn with_window(window: Duration) -> Self {
        Self { inputs: Default::default(), configured_window: window, next_window: window }
    }
    fn toggle_move_batching(&mut self) -> Duration {
        self.next_window = if !self.next_window.is_zero() { Duration::ZERO } else { self.configured_window };
        self.next_window
    }
    pub fn push(&mut self, movement: Movement) -> bool {
        self.inputs.push_back(PreviewInput {
            movement,
            batch_window: self.next_window,
            transaction: None,
            issued: false,
            issued_batch: None,
        });
        true
    }
    fn register_move(&mut self, movement: Movement, repeated: bool) -> bool {
        (!repeated || !self.next_window.is_zero()) && self.push(movement)
    }

    pub fn submitted(&mut self, pressed: Instant, transaction: kaspa_consensus_core::Hash) {
        if let Some(input) = self.inputs.iter_mut().find(|input| input.movement.pressed == pressed) {
            input.transaction = Some(transaction);
            input.issued = true;
            input.issued_batch = Some(transaction);
        }
    }
    pub fn release_prepared(&mut self, transaction: kaspa_consensus_core::Hash) {
        for input in self.inputs.iter_mut().filter(|i| i.transaction == Some(transaction)) {
            input.transaction = None;
            input.issued = false;
            input.issued_batch = None;
        }
    }
    pub fn discard(&mut self, pressed: Instant) {
        self.inputs.retain(|input| input.movement.pressed != pressed);
    }
    pub fn requeue(&mut self, movement: &Movement) {
        if let Some(input) = self.inputs.iter_mut().find(|input| input.movement.pressed == movement.pressed) {
            input.transaction = None;
            input.issued = true;
        } else {
            // An earlier coherent frame may have acknowledged this move before
            // a reorg removed it. Restore its target together with the retry.
            self.push(movement.clone());
            self.inputs.back_mut().unwrap().issued = true;
            self.inputs.make_contiguous().sort_by_key(|input| input.movement.pressed);
        }
    }
    /// Select a queued same-direction burst. Readiness is checked separately.
    /// Previously issued moves can only regroup with other
    /// members of THEIR original transaction when it needs rebuilding.
    pub fn movement_batch(&self, queue: &std::collections::VecDeque<Movement>) -> Vec<Movement> {
        let Some(first) = queue.front() else { return Vec::new() };
        let Some(first_index) = self.inputs.iter().position(|input| input.movement.pressed == first.pressed) else {
            return vec![first.clone()];
        };
        let origin = &self.inputs[first_index];
        if !origin.issued && origin.batch_window.is_zero() {
            return vec![first.clone()];
        }
        queue
            .iter()
            .zip(self.inputs.iter().skip(first_index))
            .take(MAX_MOVE_STEPS as usize)
            .take_while(|(movement, input)| {
                movement.pressed == input.movement.pressed
                    && movement.direction == first.direction
                    && if origin.issued {
                        origin.issued_batch.is_some() && input.issued_batch == origin.issued_batch
                    } else {
                        !input.issued && input.batch_window == origin.batch_window
                    }
            })
            .map(|(movement, _)| movement.clone())
            .collect()
    }
    /// Wait once from the first unissued press, without blocking other work.
    /// Full batches and previously issued retries need no collection delay.
    pub fn ready_movement_batch(&self, queue: &std::collections::VecDeque<Movement>, now: Instant) -> Vec<Movement> {
        let batch = self.movement_batch(queue);
        let Some(first) = batch.first() else { return batch };
        let input = self.inputs.iter().find(|input| input.movement.pressed == first.pressed);
        let issued = input.is_some_and(|input| input.issued);
        let window = input.map_or(self.next_window, |input| input.batch_window);
        if issued || batch.len() == MAX_MOVE_STEPS as usize || now.saturating_duration_since(first.pressed) >= window {
            batch
        } else {
            Vec::new()
        }
    }
    pub fn unissued_batch(&self, batch: &[Movement]) -> bool {
        !batch.is_empty() && batch.iter().all(|m| self.inputs.iter().any(|i| i.movement.pressed == m.pressed && !i.issued))
    }
    pub fn same_batch(left: &[Movement], right: &[Movement]) -> bool {
        left.len() == right.len() && left.iter().zip(right).all(|(a, b)| a.pressed == b.pressed && a.direction == b.direction)
    }
    /// Inspect a possible replacement without releasing intent while its old
    /// authorization still has a durable reservation.
    pub fn batch_after_cancellation(
        &self,
        queue: &std::collections::VecDeque<Movement>,
        world: &World,
        side: i64,
        accepted: &[kaspa_consensus_core::Hash],
    ) -> Vec<Movement> {
        let mut preview = self.clone();
        let mut waiting = queue.clone();
        preview.cancel_unsent(&mut waiting, world, side, accepted);
        preview.ready_movement_batch(&waiting, Instant::now())
    }
    /// Cancel any neutral opposite pair from the waiting queue, even across
    /// issued moves. Issued/retried moves stay in place. Check the complete
    /// clipped paddle path so cancellation cannot change the displayed target.
    pub fn cancel_unsent(
        &mut self,
        queue: &mut std::collections::VecDeque<Movement>,
        world: &World,
        side: i64,
        accepted: &[kaspa_consensus_core::Hash],
    ) -> usize {
        let (target, _) = self.paddle(world, side, accepted, Instant::now());
        let start = if side == 0 { world.left_y } else { world.right_y };
        let waiting = queue.iter().map(|movement| movement.pressed).collect::<std::collections::BTreeSet<_>>();
        let mut inputs = self.inputs.drain(..).collect::<Vec<_>>();
        let mut removed = std::collections::BTreeSet::new();
        loop {
            // A linear pass also bounds ordinary held-key backlogs at a wall.
            // Removing a clipped step leaves its entire suffix unchanged.
            let mut y = start;
            inputs.retain(|input| {
                let next = (y + input.movement.direction).clamp(PADDLE_MIN_Y, PADDLE_MAX_Y);
                let noop = !input.issued && waiting.contains(&input.movement.pressed) && next == y;
                y = next;
                if noop {
                    removed.insert(input.movement.pressed);
                }
                !noop
            });
            let eligible = inputs
                .iter()
                .map(|input| !input.issued && !input.batch_window.is_zero() && waiting.contains(&input.movement.pressed))
                .collect::<Vec<_>>();
            if !inputs.iter().zip(&eligible).any(|(input, eligible)| *eligible && input.movement.direction == -1)
                || !inputs.iter().zip(&eligible).any(|(input, eligible)| *eligible && input.movement.direction == 1)
            {
                break;
            }
            // Every suffix is clamp(y + shift, low, high). Precompute these
            // maps to test a nonadjacent pair without replaying the whole tail.
            let mut suffix = vec![(0_i64, PADDLE_MIN_Y, PADDLE_MAX_Y); inputs.len() + 1];
            for i in (0..inputs.len()).rev() {
                let (shift, low, high) = suffix[i + 1];
                suffix[i] = (
                    inputs[i].movement.direction + shift,
                    (PADDLE_MIN_Y + shift).clamp(low, high),
                    (PADDLE_MAX_Y + shift).clamp(low, high),
                );
            }
            let mut pair = None;
            let mut before = start;
            'search: for i in 0..inputs.len() {
                if eligible[i] {
                    let mut without_first = before;
                    for j in i + 1..inputs.len() {
                        if eligible[j] && inputs[i].movement.direction == -inputs[j].movement.direction {
                            let (shift, low, high) = suffix[j + 1];
                            if (without_first + shift).clamp(low, high) == target {
                                pair = Some((i, j));
                                break 'search;
                            }
                        }
                        without_first = (without_first + inputs[j].movement.direction).clamp(PADDLE_MIN_Y, PADDLE_MAX_Y);
                    }
                }
                before = (before + inputs[i].movement.direction).clamp(PADDLE_MIN_Y, PADDLE_MAX_Y);
            }
            let Some((first, second)) = pair else { break };
            removed.insert(inputs.remove(second).movement.pressed);
            removed.insert(inputs.remove(first).movement.pressed);
        }
        self.inputs = inputs.into();
        queue.retain(|movement| !removed.contains(&movement.pressed));
        removed.len()
    }
    pub fn clear(&mut self) {
        self.inputs.clear();
    }
    pub fn paddle(&mut self, world: &World, side: i64, accepted: &[kaspa_consensus_core::Hash], _now: Instant) -> (i64, usize) {
        self.inputs.retain(|input| match input.transaction {
            Some(txid) => !accepted.contains(&txid),
            None => true,
        });
        let accepted = if side == 0 { world.left_y } else { world.right_y };
        let predicted = self.inputs.iter().fold(accepted, |y, input| (y + input.movement.direction).clamp(PADDLE_MIN_Y, PADDLE_MAX_Y));
        (predicted, self.inputs.len())
    }
}
/// Retain authorized movements separately from their replaceable transactions.
/// Rebuild only after coherent replay proves the old transaction is neither
/// accepted nor retained as pending (including its fee descendants).
#[derive(Default)]
pub struct MovementDelivery {
    submitted: Vec<(Movement, kaspa_consensus_core::Hash)>,
    accepted: Vec<(Movement, kaspa_consensus_core::Hash)>,
}
impl MovementDelivery {
    pub fn submitted(&mut self, movement: Movement, txid: kaspa_consensus_core::Hash) {
        self.submitted.push((movement, txid));
    }
    pub fn reconcile(&mut self, accepted: &[kaspa_consensus_core::Hash], pending: &[kaspa_consensus_core::Hash]) -> Vec<Movement> {
        let mut retry = Vec::new();
        self.submitted.retain(|(movement, txid)| {
            if accepted.contains(txid) {
                self.accepted.push((movement.clone(), *txid));
                false
            } else if pending.contains(txid) {
                true
            } else {
                retry.push(movement.clone());
                false
            }
        });
        retry
    }
    pub fn reorged(&mut self, removed: &[kaspa_consensus_core::Hash]) -> Vec<(Movement, kaspa_consensus_core::Hash)> {
        let mut restored = Vec::new();
        self.accepted.retain(|(movement, txid)| {
            if removed.contains(txid) {
                restored.push((movement.clone(), *txid));
                false
            } else {
                true
            }
        });
        self.submitted.extend(restored.iter().cloned());
        restored
    }
}
#[derive(Clone)]
pub struct Display {
    pub stage: Stage,
    pub daa: u64,
    pub ready: bool,
    pub observed: Instant,
    pub clock_epoch: u64,
    pub pending: usize,
    pub payout_submitted: bool,
    pub accepted_previews: Vec<kaspa_consensus_core::Hash>,
    pub queued: usize,
    pub spending: Option<Spending>,
    pub reorgs: u64,
    pub status: String,
    pub contact_deadline: Option<u64>,
    pub contact_status: Option<String>,
    pub last_reorg: Option<ReorgEvent>,
    pub recent_transactions: std::collections::VecDeque<TransactionRecord>,
    /// Reusable games settle into queues rather than an ordinary wallet payout.
    pub settlement_hint: Option<String>,
    pub lobby_hint: Option<String>,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ReorgVisualDelta {
    score: i64,
    score_changed: bool,
    paddles: [bool; 2],
    opening_replay: bool,
}
#[derive(Clone)]
struct DrawnGame {
    daa: u64,
    score: (i64, i64),
    world: Option<crate::engine::World>,
}
impl DrawnGame {
    fn live(daa: u64, world: &crate::engine::World) -> Self {
        Self { daa, score: (world.left_score, world.right_score), world: Some(world.clone()) }
    }
    fn finished(daa: u64, result: &Finish) -> Self {
        Self { daa, score: (result.left_score, result.right_score), world: None }
    }
}
// A different opening acceptance can change the deterministic serve seed.
// Preview arrows may change silently; an already visible launch needs replay.
fn opening_needs_replay(before: &crate::engine::World, after: &crate::engine::World, daa: u64) -> bool {
    before.launch_epoch != after.launch_epoch
        && (0..before.ball_count().min(after.ball_count())).any(|index| {
            let old = before.launch_phase(index);
            let new = after.launch_phase(index);
            daa as i64 >= old
                && crate::engine::serve_choice(old, index as i64, &before.left, &before.right)
                    != crate::engine::serve_choice(new, index as i64, &after.left, &after.right)
        })
}
fn reorg_visual_delta(before: &DrawnGame, after: &Display) -> ReorgVisualDelta {
    let (corrected, opening_replay) = match &after.stage {
        Stage::Live(snapshot) => {
            let corrected = project(snapshot, before.daa).ok().map(|plan| plan.world);
            let opening_replay = before.world.as_ref().is_some_and(|previous| {
                // The opening seed can be verified before the corrected
                // checkpoint is drawable. Score and paddle comparisons still
                // require a projection at the DAA that was actually shown.
                let mut current = snapshot.court.state.clone();
                current.start(snapshot.court.utxo.block_daa_score).is_ok() && opening_needs_replay(previous, &current, before.daa)
            });
            (corrected.map(|world| DrawnGame::live(before.daa, &world)), opening_replay)
        }
        _ => {
            let result = rematch_result(&after.stage).filter(|result| result.end_daa <= before.daa as i64);
            (result.map(|result| DrawnGame::finished(before.daa, &result)), false)
        }
    };
    let after_score = corrected.as_ref().map_or(before.score, |game| game.score);
    let paddles = before
        .world
        .as_ref()
        .zip(corrected.as_ref().and_then(|game| game.world.as_ref()))
        .map_or([false; 2], |(old, new)| [old.left_y != new.left_y, old.right_y != new.right_y]);
    ReorgVisualDelta {
        score: (after_score.0 + after_score.1) - (before.score.0 + before.score.1),
        score_changed: before.score != after_score,
        paddles,
        opening_replay,
    }
}
fn same_game_outcome(before: &Display, after: &Display) -> bool {
    let Some(before) = rematch_result(&before.stage) else { return false };
    let Some(after) = rematch_result(&after.stage) else { return false };
    // Acceptance timing can change across a reorg without changing anything
    // the players won, lost or saw happen on court.
    before.stake_per_player == after.stake_per_player
        && before.win_score == after.win_score
        && before.left_score == after.left_score
        && before.right_score == after.right_score
        && before.winner == after.winner
}
fn settlement_rank(stage: &Stage) -> Option<u8> {
    match stage {
        Stage::Live(snapshot) if snapshot.court.state.ended() => Some(0),
        Stage::Collecting(_) => Some(1),
        Stage::Reclaimed(_) => Some(2),
        _ => None,
    }
}
fn virtual_daa_rewound(previous: Option<ClockSample>, after: ClockSample) -> bool {
    previous.is_some_and(|before| before.source == after.source && before.observed < after.observed && after.daa < before.daa)
}
/// Incomplete replay may temporarily remove actors that a later batch restores.
/// Keep drawing the last coherent state, labelled as synchronizing; spending
/// still uses the current display's readiness. Epoch changes forbid reuse.
pub fn court_display<'a>(current: &'a Display, coherent: Option<&'a Display>) -> &'a Display {
    if !current.ready
        && let Some(previous) = coherent.filter(|previous| previous.clock_epoch == current.clock_epoch)
    {
        return previous;
    }
    current
}
static DEBUG_PADDLES: AtomicBool = AtomicBool::new(false);
pub fn set_debug_paddles(enabled: bool) {
    DEBUG_PADDLES.store(enabled, Ordering::Relaxed);
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RematchOffer {
    Host { code: String, summary: String },
    Guest,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RematchRequest {
    Host,
    Join(String),
}

#[cfg(test)]
mod rematch_request_tests {
    use super::*;
    #[test]
    fn invalidating_offer_clears_an_already_queued_request() {
        let ui = Frontend::new(false, false, 0, "devnet", Arc::new(AtomicBool::new(true))).unwrap();
        for offer in [None, Some(RematchOffer::Guest)] {
            let mut shared = ui.rematch.lock().unwrap();
            shared.offer = offer;
            shared.request = Some(RematchRequest::Join("queued before rollback".into()));
            drop(shared);
            ui.offer_rematch(None);
            assert_eq!(ui.take_rematch_request(), None);
        }
    }
}

pub fn rematch_usable(d: &Display) -> bool {
    // An accepted outcome does not expire with live-ball interpolation samples.
    // Explicit rollback invalidation, rather than RPC timing, withdraws offers.
    rematch_result(&d.stage).is_some()
}
pub fn payout_status(stage: &Stage, submitted: bool) -> &'static str {
    if matches!(stage, Stage::Reclaimed(_)) {
        "Payout accepted on chain."
    } else if submitted {
        "Payout submitted; waiting for chain acceptance."
    } else {
        "Result accepted. Payout pending."
    }
}
pub fn rematch_payout_complete(stage: &Stage, working: bool) -> bool {
    // Reclaimed is authoritative even if old conflicting intents remain journaled.
    matches!(stage, Stage::Reclaimed(_)) && !working
}
pub fn rematch_result(stage: &Stage) -> Option<Finish> {
    match stage {
        Stage::Live(snapshot) if snapshot.court.state.ended() => Some(snapshot.court.state.result()),
        Stage::Collecting(snapshot) => Some(snapshot.collector.state.finish.clone()),
        Stage::Reclaimed(result) => Some(result.clone()),
        _ => None,
    }
}
/// Compact the receipt and wrap codes instead of truncating them at the edge.
pub fn wrap_rematch_frame(frame: &str, width: usize) -> String {
    frame
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with("+---"))
        .flat_map(|line| {
            if line.starts_with("CODE: ") && line.split_whitespace().count() > 2 {
                let mut rows = vec![];
                let mut row = String::new();
                for group in line.split_whitespace() {
                    if !row.is_empty() && row.chars().count() + 1 + group.chars().count() > width.max(1) {
                        rows.push(std::mem::take(&mut row));
                    }
                    if !row.is_empty() {
                        row.push(' ');
                    }
                    row.push_str(group);
                }
                if !row.is_empty() {
                    rows.push(row);
                }
                return rows;
            }
            line.chars().collect::<Vec<_>>().chunks(width.max(1)).map(|chunk| chunk.iter().collect::<String>()).collect::<Vec<_>>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}
pub fn rematch_frame(completed: &str, controls: &RematchControls, requested: bool) -> String {
    let instructions = if requested { controls.selected_text() } else { controls.text() };
    format!("{completed}\n\n------------------------------\n{instructions}")
}
#[derive(Default)]
struct RematchShared {
    offer: Option<RematchOffer>,
    revision: u64,
    request: Option<RematchRequest>,
}
/// Local draft only; never authorizes funding or submits an RPC.
#[derive(Default)]
pub struct RematchControls {
    revision: Option<u64>,
    offer: Option<RematchOffer>,
    draft: String,
    message: String,
}
impl RematchControls {
    /// Returns true once on entry so the terminal owner can call begin_prompt.
    pub fn sync(&mut self, offer: Option<&RematchOffer>, usable: bool, revision: u64) -> bool {
        let offer = offer.filter(|_| usable);
        if self.revision == offer.map(|_| revision) && self.offer.as_ref() == offer {
            return false;
        }
        self.draft.clear();
        self.message.clear();
        self.offer = offer.cloned();
        self.revision = offer.map(|_| revision);
        offer.is_some()
    }
    pub fn key(&mut self, key: PromptKey) -> Option<RematchRequest> {
        match self.offer.as_ref()? {
            RematchOffer::Host { .. } => matches!(key, PromptKey::Enter).then_some(RematchRequest::Host),
            RematchOffer::Guest => {
                match key {
                    PromptKey::Character(ch) if !ch.is_control() => {
                        self.draft.push(ch);
                        self.message.clear();
                    }
                    PromptKey::Backspace => {
                        self.draft.pop();
                        self.message.clear();
                    }
                    PromptKey::Enter => {
                        let code = self.draft.trim();
                        if super::node::invitations::parse_rendezvous_code(code).is_ok() {
                            return Some(RematchRequest::Join(code.to_string()));
                        }
                        self.message = "Invalid game code; paste a complete rematch code.".into();
                    }
                    _ => {}
                }
                None
            }
        }
    }
    pub fn text(&self) -> String {
        match &self.offer {
            Some(RematchOffer::Host { code, summary }) => format!(
                "REMATCH\n{summary}\nShare this code with your opponent:\nCODE: {code}\nSame wager and settings. Starts automatically when the guest joins.\n>>> Enter: wait for rematch <<<\nEsc: main menu"
            ),
            Some(RematchOffer::Guest) => format!(
                "REMATCH\nSame settings; a new matching stake is required.\nTerms are checked automatically; no second approval.\n>>> Paste rematch code, then Enter <<<\nCODE: {}▏\n{}\nEsc: main menu",
                self.draft, self.message
            ),
            None => String::new(),
        }
    }
    fn selected_text(&self) -> String {
        let code = match &self.offer {
            Some(RematchOffer::Host { code, .. }) => code.as_str(),
            Some(RematchOffer::Guest) => self.draft.trim(),
            None => return String::new(),
        };
        format!("REMATCH SELECTED - PLEASE WAIT\nCODE: {code}\nWaiting for the previous payout before starting.\nEsc: cancel rematch")
    }
}

type PlaybackClockFeed = Arc<Mutex<Option<(ClockSample, Option<u64>)>>>;

pub struct Frontend {
    pub input: Receiver<Movement>,
    pub quit: Arc<AtomicBool>,
    navigation: Arc<tokio::sync::Notify>,
    stop: Arc<AtomicBool>,
    display: Option<Arc<Mutex<Option<Display>>>>,
    worker: Option<JoinHandle<()>>,
    clock: PlaybackClockFeed,
    preview: Arc<Mutex<InputPreview>>,
    rematch: Arc<Mutex<RematchShared>>,
}
impl Frontend {
    pub fn new(play: bool, interactive: bool, side: i64, network: &str, big_scores: Arc<AtomicBool>) -> Result<Self> {
        let debug_paddles = DEBUG_PADDLES.load(Ordering::Relaxed);
        use super::terminal::{GameplayCommand, gameplay_line};
        let (send, input) = mpsc::channel();
        let quit = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let clock_feed = Arc::new(Mutex::new(None::<(ClockSample, Option<u64>)>));
        let configured_window = Duration::from_millis(move_batch_ms());
        let can_toggle_batching = !configured_window.is_zero();
        let preview = Arc::new(Mutex::new(InputPreview::with_window(configured_window)));
        let navigation = Arc::new(tokio::sync::Notify::new());
        let rematch = Arc::new(Mutex::new(RematchShared::default()));
        let mut frontend = Self {
            input,
            quit: quit.clone(),
            navigation: navigation.clone(),
            stop: stop.clone(),
            display: None,
            worker: None,
            clock: clock_feed.clone(),
            preview: preview.clone(),
            rematch: rematch.clone(),
        };
        if play {
            let terminal = Terminal::new()?;
            if !terminal.is_screen() {
                return Err("ASCII play requires a terminal; use --json for pipes".into());
            }
            terminal.begin_prompt()?;
            let display = Arc::new(Mutex::new(None));
            let receive = display.clone();
            frontend.display = Some(display);
            let title = format!("PONG | KASPA {} | {}", network.to_uppercase(), if side == 0 { "YOU: LEFT" } else { "YOU: RIGHT" });
            let unit = if network.starts_with("testnet") { "TKAS" } else { "KAS" };
            let runtime = tokio::runtime::Handle::try_current().ok();
            frontend.worker = Some(std::thread::spawn(move || {
                let mut rematch_controls = RematchControls::default();
                let mut preparing_rematch = None;
                let mut current: Option<Display> = None;
                let mut coherent: Option<Display> = None;
                let mut playback = BufferedCourt::default();
                let mut final_board = FinalBoard::default();
                let mut receipt_started = None;
                let mut first_receipt_hint = None;
                let mut show_big_scores = big_scores.load(Ordering::Relaxed);
                let mut effects = ascii::CourtEffects::with_big_scores(show_big_scores);
                let mut audio = crate::sound::GameAudio::new();
                let mut clock = ObservedClock::with_base(playback_base());
                let mut notice = String::new();
                let mut notice_at = Instant::now();
                let mut reorg_notices = ReorgNotices::default();
                let mut rewind_notice = RewindNotice::default();
                let mut correction_notice: Option<(String, Instant)> = None;
                let mut paddle_reorg_until: [Option<Instant>; 2] = [None, None];
                let mut drawn_game: Option<DrawnGame> = None;
                let mut held_game: Option<DrawnGame> = None;
                let mut last_clock: Option<ClockSample> = None;
                let mut clock_deliveries = Vec::new();
                let mut playback_ceiling: Option<(u64, Instant)> = None;
                let mut playback_log_at = Instant::now();
                let mut first_live = None;
                let mut rendered_start = false;
                let mut leave_prompt = false;
                let mut previous_frame = Instant::now();
                while !stop.load(Ordering::Relaxed) {
                    let frame_started = Instant::now();
                    let frame_gap = frame_started.saturating_duration_since(previous_frame);
                    previous_frame = frame_started;
                    if quit.load(Ordering::Relaxed) {
                        break;
                    }
                    let latest = receive.lock().expect("display mutex").take();
                    if let Some(display) = latest {
                        let mut reset_playback = false;
                        let mut replay_correction = false;
                        let mut correction = None;
                        reorg_notices.observe(display.last_reorg.as_ref(), Instant::now());
                        let game_reorg = display.last_reorg.as_ref().is_some_and(|event| {
                            event.affects_game()
                                && coherent.as_ref().and_then(|d| d.last_reorg.as_ref()).map(|r| &r.id) != Some(&event.id)
                        });
                        let reorg =
                            display.ready && (game_reorg || coherent.as_ref().is_some_and(|d| d.clock_epoch != display.clock_epoch));
                        if reorg {
                            let mut shared = rematch.lock().expect("rematch mutex");
                            shared.offer = None;
                            shared.revision = shared.revision.wrapping_add(1);
                            rematch_controls.sync(None, false, shared.revision);
                            let visible_daa = drawn_game.as_ref().map_or_else(|| clock.sample(Instant::now()), |game| game.daa);
                            playback.discard_unshown(visible_daa);
                            if let Some(before) = drawn_game.as_ref() {
                                let delta = reorg_visual_delta(before, &display);
                                let mut labels = Vec::new();
                                if delta.score_changed {
                                    labels.push(
                                        (if delta.score > 0 {
                                            "GOAL ADDED"
                                        } else if delta.score < 0 {
                                            "GOAL REVERSED"
                                        } else {
                                            "SCORE CORRECTED"
                                        })
                                        .to_string(),
                                    );
                                }
                                if delta.opening_replay {
                                    labels.push("OPENING CORRECTED".to_string());
                                }
                                if delta.score_changed || delta.opening_replay {
                                    reset_playback = true;
                                    correction = Some(delta);
                                    replay_correction = matches!(display.stage, Stage::Live(_));
                                    effects.reset_timeline();
                                    audio.reset_timeline();
                                    final_board.clear();
                                    held_game = None;
                                }
                                if delta.paddles.iter().any(|changed| *changed) {
                                    labels.push("PADDLE ADJUSTED".to_string());
                                    let until = Instant::now() + Duration::from_millis(1400);
                                    for (side, changed) in delta.paddles.into_iter().enumerate() {
                                        if changed {
                                            paddle_reorg_until[side] = Some(until);
                                        }
                                    }
                                }
                                if !labels.is_empty() {
                                    correction_notice = Some((format!("REORG · {}", labels.join(" · ")), Instant::now()));
                                }
                            }
                            if let Some(before) = coherent.as_ref()
                                && same_game_outcome(before, &display)
                                && settlement_rank(&display.stage) < settlement_rank(&before.stage)
                            {
                                correction_notice =
                                    Some(("REORG · RESULT UNCHANGED · SETTLEMENT RECONFIRMING".into(), Instant::now()));
                            }
                        }
                        let opening = display.ready && first_live.is_none() && matches!(display.stage, Stage::Live(_));
                        let now = Instant::now();
                        if opening {
                            first_live = Some(now);
                            playback = BufferedCourt::default();
                        }
                        if display.ready {
                            if let Some(delta) = correction {
                                crate::node::rpc::startup::diagnostic(
                                    &serde_json::json!({
                                        "type": "playback_correction", "accepted_snapshot_daa": display.daa,
                                        "visible_daa": clock.sample(now), "replay": replay_correction,
                                        "reset_playback": reset_playback, "buffer_daa": clock.reserve,
                                        "observed_unix_ms": crate::node::client::now_ms(),
                                        "score_changed": delta.score_changed, "opening_replayed": delta.opening_replay,
                                        "previous_epoch": coherent.as_ref().map(|old| old.clock_epoch), "epoch": display.clock_epoch,
                                    })
                                    .to_string(),
                                );
                            }
                            if reset_playback {
                                playback = BufferedCourt::default();
                            }
                            coherent = Some(display.clone());
                            playback.push(display.clone());
                        }
                        let drawing = court_display(&display, coherent.as_ref());
                        let minimum = playback.minimum();
                        let sample = clock_feed.lock().expect("clock mutex").map(|(sample, _)| sample);
                        let target =
                            sample.filter(|sample| clock_matches(drawing, sample, now)).map_or(drawing.daa, |sample| sample.daa);
                        if replay_correction {
                            let previous_daa = drawn_game.as_ref().map_or_else(|| clock.sample(now), |game| game.daa);
                            clock.rewind(target, minimum, now);
                            rewind_notice.start(previous_daa, now);
                        } else {
                            clock.update(target, minimum, opening || reset_playback, now);
                        }
                        current = Some(display);
                    }
                    if let Some(d) = &current {
                        let d = court_display(d, coherent.as_ref());
                        let sample = *clock_feed.lock().expect("clock mutex");
                        if let Some((sample, rpc_finished_ms)) = sample.filter(|(sample, _)| clock_matches(d, sample, Instant::now()))
                        {
                            let now = Instant::now();
                            if let Some(rpc_finished_ms) = rpc_finished_ms
                                && last_clock.is_none_or(|last| last.observed != sample.observed)
                                && matches!(d.stage, Stage::Live(_))
                            {
                                clock_deliveries.push(serde_json::json!({
                                    "epoch": sample.epoch, "virtual_daa": sample.daa,
                                    "rpc_finished_unix_ms": rpc_finished_ms,
                                    "playback_received_unix_ms": crate::node::client::now_ms(),
                                    "publish_to_playback_ms": now.saturating_duration_since(sample.observed).as_millis(),
                                }));
                            }
                            let minimum = playback.minimum();
                            if virtual_daa_rewound(last_clock, sample) {
                                let visible = clock.sample(now);
                                if let Some(game) = drawn_game.as_ref().filter(|game| game.daa > sample.daa) {
                                    rewind_notice.start(game.daa, now);
                                }
                                if visible > sample.daa {
                                    effects.reset_timeline();
                                    audio.reset_timeline();
                                    final_board.clear();
                                    held_game = None;
                                }
                                clock.correct_tip(sample.daa, minimum, now);
                                let row = serde_json::json!({"type": "playback_correction",
                                    "previous_virtual_daa": last_clock.map(|old| old.daa),
                                    "virtual_daa": sample.daa, "accepted_snapshot_daa": d.daa,
                                    "visible_daa": visible, "virtual_daa_decreased": true,
                                    "reset_playback": visible > sample.daa, "buffer_daa": clock.reserve});
                                if let Some(runtime) = &runtime {
                                    runtime.spawn_blocking(move || crate::node::rpc::startup::diagnostic(&row.to_string()));
                                }
                            } else {
                                clock.update(sample.daa, minimum, false, now);
                            }
                            last_clock = Some(sample);
                        }
                    }
                    // Use only the current accepted state, never coherent/playback fallback.
                    let mut shared = rematch.lock().expect("rematch mutex");
                    let usable = current.as_ref().is_some_and(rematch_usable);
                    if rematch_controls.sync(shared.offer.as_ref(), usable, shared.revision) {
                        terminal.begin_menu_page();
                    }
                    let rematch_active = usable && shared.offer.is_some();
                    let active_match = current.as_ref().is_some_and(|d| matches!(&d.stage, Stage::Live(s) if !s.court.state.ended()));
                    if finish_leave_request(&mut leave_prompt, active_match, usable) {
                        shared.request = None;
                        quit.store(true, Ordering::Relaxed);
                    } else if rematch_active {
                        let keys = if matches!(shared.offer, Some(RematchOffer::Guest)) {
                            terminal.prompt_text_keys(Duration::ZERO)
                        } else {
                            terminal.prompt_key(Duration::ZERO).map(|key| key.into_iter().collect())
                        };
                        match keys {
                            Ok(keys) => {
                                for key in keys {
                                    match key {
                                        PromptKey::Back | PromptKey::Exit => {
                                            shared.request = None;
                                            quit.store(true, Ordering::Relaxed);
                                            break;
                                        }
                                        key if shared.request.is_none() => {
                                            if let Some(request) = rematch_controls.key(key) {
                                                let _ = terminal.draw_with_panels("REMATCH\n\nPreparing the next game…", None, None);
                                                preparing_rematch = Some(shared.revision);
                                                shared.request = Some(request);
                                                navigation.notify_one();
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            Err(_) => quit.store(true, Ordering::Relaxed),
                        }
                    }

                    let rematch_transition = rematch_active && preparing_rematch == Some(shared.revision);
                    drop(shared);
                    let was_leaving = leave_prompt;
                    if leave_prompt {
                        match terminal.prompt_key(Duration::ZERO) {
                            Ok(Some(key)) => {
                                if let Some(decision) = leave_match_decision(key) {
                                    leave_prompt = false;
                                    let _ = terminal.begin_prompt();
                                    if decision {
                                        quit.store(true, Ordering::Relaxed);
                                    }
                                }
                            }
                            Err(_) => {
                                quit.store(true, Ordering::Relaxed);
                                break;
                            }
                            _ => {}
                        }
                    }
                    let commands = if rematch_active || was_leaving || quit.load(Ordering::Relaxed) {
                        Vec::new()
                    } else {
                        match terminal.gameplay_inputs() {
                            Ok(commands) => commands,
                            Err(_) => {
                                quit.store(true, Ordering::Relaxed);
                                break;
                            }
                        }
                    };
                    for (command, repeated) in commands {
                        if command == GameplayCommand::Exit {
                            if active_match {
                                leave_prompt = true;
                                let _ = terminal.begin_prompt();
                            } else {
                                quit.store(true, Ordering::Relaxed);
                            }
                            break;
                        }
                        if command == GameplayCommand::DismissNotice {
                            reorg_notices.dismiss();
                            continue;
                        }
                        if command == GameplayCommand::ToggleSound {
                            notice = if audio.toggle() { "Sound muted" } else { "Sound on" }.into();
                            notice_at = Instant::now();
                            continue;
                        }
                        if command == GameplayCommand::ToggleMoveBatching {
                            preview.lock().expect("preview mutex").toggle_move_batching();
                            continue;
                        }
                        if command == GameplayCommand::ToggleBigScores {
                            show_big_scores = !big_scores.fetch_xor(true, Ordering::Relaxed);
                            effects.set_big_scores(show_big_scores);
                            final_board.clear();
                            continue;
                        }
                        let direction = match command {
                            GameplayCommand::Up => -1,
                            GameplayCommand::Down => 1,
                            _ => continue,
                        };
                        let can_move = current.as_ref().is_some_and(|d| {
                            let accepted = court_display(d, coherent.as_ref());
                            matches!(&accepted.stage, Stage::Live(s) if
                                    (d.contact_deadline.is_some_and(|deadline| d.daa >= deadline) && !s.court.state.ended())
                                    || project(s,accepted.daa).is_ok_and(|v| !v.world.ended()))
                        });
                        if !can_move {
                            notice = "Input not sent: waiting for a synchronized live game.".into();
                        } else {
                            let movement = Movement { direction, pressed: Instant::now() };
                            let mut preview = preview.lock().expect("preview mutex");
                            if !preview.register_move(movement.clone(), repeated) {
                                continue;
                            }
                            if send.send(movement.clone()).is_err() {
                                preview.discard(movement.pressed);
                                notice = "Input not sent: game worker has stopped.".into();
                            } else {
                                notice.clear();
                            }
                        }
                        notice_at = Instant::now();
                    }
                    let columns = crossterm::terminal::size().map(|(w, _)| w.saturating_sub(3) as usize).unwrap_or(128);
                    let mut start_frame = None;
                    let mut showing_receipt = false;
                    if quit.load(Ordering::Relaxed) {
                        let _ = terminal.draw_with_panels("Returning to main menu…", None, None);
                        navigation.notify_one();
                        break;
                    }
                    if rematch_transition {
                        std::thread::park_timeout(Duration::from_millis(33));
                        continue;
                    }
                    let mut drawn = None;
                    let frame = if let Some(d) = &current {
                        let frame_time = Instant::now();
                        let live = d.ready && d.observed.elapsed() <= SNAPSHOT_LIFETIME;
                        let responsive = court_display(d, coherent.as_ref()).observed.elapsed() <= SNAPSHOT_LIFETIME;
                        let footer = format!(
                            "{} | render lag: {:.0} DAA | pending tx: {}/3 | keys: {} | reorgs: {}",
                            if live {
                                "SYNCED"
                            } else if responsive {
                                "CATCHING UP"
                            } else {
                                "PAUSED"
                            },
                            clock.observed_lag(frame_time),
                            d.pending,
                            d.queued,
                            d.reorgs
                        );
                        let status = if !live && d.status == crate::node::rpc::DNS_RETRY_STATUS {
                            &d.status
                        } else if let Some(status) = d.contact_status.as_deref() {
                            status
                        } else if d.contact_deadline.is_none()
                            && matches!(&d.stage, Stage::Live(s) if d.ready && project(s,d.daa).is_ok_and(|v| v.world.ended()))
                        {
                            "Projected result; on-chain finalization is still pending"
                        } else if !live && d.observed.elapsed() > SNAPSHOT_LIFETIME {
                            "Connection delayed—reconnecting; inputs paused"
                        } else if !d.ready {
                            "Catching up—your inputs are kept locally"
                        } else if notice_at.elapsed() < Duration::from_secs(3) {
                            &notice
                        } else if !debug_paddles && d.status == "Following accepted chain" {
                            ""
                        } else {
                            &d.status
                        };
                        let daa = clock.sample(frame_time);
                        let at_ceiling = rendered_start && live && matches!(d.stage, Stage::Live(_)) && daa == clock.target;
                        if let Some((target, since)) = playback_ceiling.take_if(|(target, _)| !at_ceiling || *target != clock.target)
                            && let Some(runtime) = &runtime
                            && frame_time.saturating_duration_since(since) >= Duration::from_millis(150)
                        {
                            let row = serde_json::json!({
                                "type": "gameplay_playback_ceiling",
                                "observed_unix_ms": crate::node::client::now_ms(),
                                "duration_ms": frame_time.saturating_duration_since(since).as_millis(),
                                "held_daa": target, "next_target_daa": clock.target,
                                "target_advanced": clock.target > target,
                            });
                            runtime.spawn_blocking(move || crate::node::rpc::startup::diagnostic(&row.to_string()));
                        }
                        if at_ceiling {
                            playback_ceiling.get_or_insert((clock.target, frame_time));
                        }
                        if matches!(d.stage, Stage::Live(_)) && playback_log_at.elapsed() >= Duration::from_secs(1) {
                            playback_log_at = frame_time;
                            let row = serde_json::json!({"type": "gameplay_playback_clock",
                                "observed_unix_ms": crate::node::client::now_ms(),
                                "virtual_daa": last_clock.filter(|sample| clock_matches(d, sample, frame_time)).map(|sample| sample.daa),
                                "accepted_snapshot_daa": d.daa, "visible_daa": daa, "target_daa": clock.target,
                                "buffer_daa": clock.reserve, "rate": clock.rate, "ready": d.ready,
                                "snapshot_age_ms": d.observed.elapsed().as_millis(),
                                "clock_deliveries": std::mem::take(&mut clock_deliveries)});
                            if let Some(runtime) = &runtime {
                                runtime.spawn_blocking(move || crate::node::rpc::startup::diagnostic(&row.to_string()));
                            }
                        }
                        let fractional_daa = clock.fractional(frame_time);
                        let drawing = playback.drawing(daa).unwrap_or_else(|| court_display(d, coherent.as_ref()));
                        if let Stage::Live(s) = &drawing.stage {
                            // Clock samples are bounded by snapshot freshness and
                            // epoch. A brief replay gap must not rewind the court.
                            if let Ok(view) = project(s, daa) {
                                drawn = Some(DrawnGame::live(daa, &view.world));
                                if !rendered_start && first_live.is_some() {
                                    start_frame = Some((
                                        s.court.outpoint.transaction_id,
                                        view.world.serve_until.saturating_sub(daa as i64).max(0),
                                    ));
                                }
                                effects.observe(s, &view.world, daa, frame_time);
                                audio.world(s, &view.world, daa);
                                let goal_notice = effects.goal_notice(frame_time);
                                let extra_goal_notices = effects.extra_goal_notices(frame_time);
                                let impact = effects.sample(daa, fractional_daa, frame_time);
                                let extra_impacts = effects.extra_impacts(daa, fractional_daa, frame_time);
                                let hold_final_balls =
                                    view.world.ended() && effects.final_goal_in_flight(&view.world.result(), columns);
                                let has_goal_notice = goal_notice.is_some() || extra_goal_notices.iter().any(Option::is_some);
                                if view.world.ended() && (d.contact_deadline.is_none() || s.court.state.ended()) {
                                    let result = view.world.result();
                                    let board = ascii::court_frame_with_world(
                                        s,
                                        &view.world,
                                        daa,
                                        ascii::FrameText {
                                            status,
                                            title: &title,
                                            controls: "Result pending; Esc: main menu.",
                                            footer: &footer,
                                        },
                                        ascii::CourtPresentation {
                                            columns,
                                            fractional_daa,
                                            reorg_paddles: std::array::from_fn(|side| {
                                                paddle_reorg_until[side].is_some_and(|until| frame_time < until)
                                            }),
                                            impact,
                                            goal_notice,
                                            extra_impacts,
                                            extra_goal_notices,
                                            hold_final_balls,
                                            big_scores: show_big_scores,
                                            ..Default::default()
                                        },
                                    )
                                    .ok()
                                    .map(|board| effects.dissolve_final_balls(board, &result, columns, frame_time));
                                    if board.is_some() {
                                        held_game = drawn.clone();
                                    }
                                    let held = final_board.show(board.clone(), true, frame_time).map(str::to_owned);
                                    if board.is_none() && held.is_some() {
                                        drawn = held_game.clone();
                                    }
                                    (has_goal_notice || hold_final_balls).then_some(board).flatten().or(held).unwrap_or_else(|| {
                                        showing_receipt = true;
                                        drawn = Some(DrawnGame::finished(daa, &result));
                                        completed_frame(
                                            &result,
                                            Some(side),
                                            &title,
                                            "Projected result; on-chain finalization is still pending",
                                            d.spending.as_ref(),
                                            unit,
                                        )
                                    })
                                } else {
                                    // Own-paddle feedback follows current accepted
                                    // state plus local intent, not the delayed ball.
                                    // Otherwise an accepted key would snap back
                                    // until playback reached its timestamp.
                                    let accepted = court_display(d, coherent.as_ref());
                                    let own_world = match &accepted.stage {
                                        Stage::Live(current) => project(current, accepted.daa).ok().map(|p| p.world),
                                        _ => None,
                                    };
                                    let (y, count) = preview.lock().expect("preview mutex").paddle(
                                        own_world.as_ref().unwrap_or(&view.world),
                                        side,
                                        &accepted.accepted_previews,
                                        Instant::now(),
                                    );
                                    let shown_y = if side == 0 { view.world.left_y } else { view.world.right_y };
                                    let show_target = y != shown_y;
                                    let reorg_paddles = paddle_reorg_until.map(|until| until.is_some_and(|until| frame_time < until));
                                    let legend = paddle_legend(debug_paddles, count);
                                    let status = if d.contact_status.is_some() {
                                        if reorg_paddles.contains(&true) {
                                            format!("{status} | {BLUE_PADDLE_LEGEND}")
                                        } else {
                                            status.to_owned()
                                        }
                                    } else if status.is_empty() {
                                        legend
                                    } else {
                                        format!("{legend} | {status}")
                                    };
                                    let mut frame = ascii::court_frame_with_world(
                                        s,
                                        &view.world,
                                        daa,
                                        ascii::FrameText {
                                            status: &status,
                                            title: &title,
                                            controls: if can_toggle_batching {
                                                "↑/↓ or W/S: move · B: batch · G: big scores · M: sound · Esc: leave"
                                            } else {
                                                "↑/↓ or W/S: move · G: big scores · M: sound · Esc: leave"
                                            },
                                            footer: &footer,
                                        },
                                        ascii::CourtPresentation {
                                            columns,
                                            fractional_daa,
                                            accepted_paddles: own_world.as_ref().map(|w| (w.left_y, w.right_y)),
                                            reorg_paddles,
                                            debug_paddles,
                                            sparkles: true,
                                            countdown_pulse: true,
                                            preview: show_target.then_some((side, y)),
                                            impact,
                                            goal_notice,
                                            extra_impacts,
                                            extra_goal_notices,
                                            hold_final_balls,
                                            big_scores: show_big_scores,
                                            ..Default::default()
                                        },
                                    )
                                    .unwrap_or_else(|e| format!("{title}\n{e}"));
                                    if view.world.ended() {
                                        frame = effects.dissolve_final_balls(frame, &view.world.result(), columns, frame_time);
                                    }
                                    final_board.show(Some(frame.clone()), false, Instant::now());
                                    held_game = drawn.clone();
                                    frame
                                }
                            } else {
                                format!("{title}\nWaiting for a coherent game clock")
                            }
                        } else if let Stage::Collecting(s) = &drawing.stage {
                            let finished = &s.collector.state.finish;
                            audio.finished_goal(finished);
                            let board = effects.finished_frame(finished, &title, status, &footer, columns, frame_time);
                            if board.is_some() {
                                held_game = Some(DrawnGame::finished(daa, finished));
                            }
                            let held = final_board.show(board.clone(), true, frame_time).map(str::to_owned);
                            drawn = held_game.clone();
                            let has_notice = effects.final_goal_in_flight(finished, columns)
                                || effects.goal_notice(frame_time).is_some()
                                || effects.extra_goal_notices(frame_time).iter().any(Option::is_some);
                            has_notice.then_some(board).flatten().or(held).unwrap_or_else(|| {
                                showing_receipt = true;
                                drawn = Some(DrawnGame::finished(daa, finished));
                                audio.outcome(finished, Some(side));
                                completed_frame(
                                    finished,
                                    Some(side),
                                    &title,
                                    d.settlement_hint.as_deref().unwrap_or_else(|| payout_status(&d.stage, d.payout_submitted)),
                                    d.spending.as_ref(),
                                    unit,
                                )
                            })
                        } else if let Stage::Reclaimed(result) = &drawing.stage {
                            audio.finished_goal(result);
                            let board = effects.finished_frame(result, &title, status, &footer, columns, frame_time);
                            if board.is_some() {
                                held_game = Some(DrawnGame::finished(daa, result));
                            }
                            let held = final_board.show(board.clone(), true, frame_time).map(str::to_owned);
                            drawn = held_game.clone();
                            let has_notice = effects.final_goal_in_flight(result, columns)
                                || effects.goal_notice(frame_time).is_some()
                                || effects.extra_goal_notices(frame_time).iter().any(Option::is_some);
                            has_notice.then_some(board).flatten().or(held).unwrap_or_else(|| {
                                showing_receipt = true;
                                drawn = Some(DrawnGame::finished(daa, result));
                                audio.outcome(result, Some(side));
                                completed_frame(
                                    result,
                                    Some(side),
                                    &title,
                                    d.settlement_hint.as_deref().unwrap_or("Payout accepted on chain."),
                                    d.spending.as_ref(),
                                    unit,
                                )
                            })
                        } else {
                            let phase = match &drawing.stage {
                                Stage::AwaitingLobby => "Waiting for lobby acceptance",
                                Stage::Lobby(_) if matches!(d.stage, Stage::Live(_)) => "Start accepted; buffering the court",
                                Stage::Lobby(_) if side == 1 => "Starting game",
                                Stage::Lobby(_) => "Waiting for the host (RIGHT) to fund and start",
                                Stage::Cancelled => "Lobby cancelled",
                                _ => unreachable!(),
                            };
                            format!(
                                "{title}\n\n{phase}\n\n{}\n\n{footer}\n\n{status}\nEsc: main menu (match stays active; no automatic refund).\n",
                                d.lobby_hint.as_deref().unwrap_or("")
                            )
                        }
                    } else {
                        format!(
                            "{title}\n\nConnecting and synchronizing...\nEsc: main menu (match stays active; no automatic refund).\n"
                        )
                    };
                    let frame = if rematch_active && showing_receipt {
                        if let Some(d) = &current {
                            if let Some(result) = rematch_result(&d.stage) {
                                showing_receipt = true;
                                drawn = Some(DrawnGame::finished(clock.sample(Instant::now()), &result));
                                let payout =
                                    d.settlement_hint.as_deref().unwrap_or_else(|| payout_status(&d.stage, d.payout_submitted));
                                let requested = rematch.lock().expect("rematch mutex").request.is_some();
                                rematch_frame(
                                    &completed_frame(&result, Some(side), &title, payout, d.spending.as_ref(), unit),
                                    &rematch_controls,
                                    requested,
                                )
                            } else {
                                frame
                            }
                        } else {
                            frame
                        }
                    } else {
                        frame
                    };
                    let frame = if leave_prompt {
                        showing_receipt = false;
                        "LEAVE MATCH?\n\nYour game continues while this screen is open.\n\nYour wager remains in play.\nA response timeout can lose the wager.\n\n>>> Esc / q: keep playing <<<\nEnter: leave and return to menu".to_string()
                    } else {
                        frame
                    };
                    let frame = if showing_receipt {
                        frame
                    } else if let Some(spending) = current.as_ref().and_then(|d| d.spending.as_ref()) {
                        live_fee_header(&frame, Some(spending), unit)
                    } else {
                        format!("Game fees: waiting for history | {frame}")
                    };
                    let frame = if !leave_prompt && !showing_receipt && drawn.as_ref().is_some_and(|game| game.world.is_some()) {
                        let window = preview.lock().expect("preview mutex").next_window;
                        format!("{} | {frame}", batching_header(window, can_toggle_batching))
                    } else {
                        frame
                    };
                    let now = Instant::now();
                    let frame = if showing_receipt {
                        let first = *first_receipt_hint.get_or_insert_with(|| NEXT_COMPLETION_HINT.fetch_add(1, Ordering::Relaxed));
                        receipt_with_tip(&frame, first, now.saturating_duration_since(*receipt_started.get_or_insert(now)))
                    } else {
                        receipt_started = None;
                        frame
                    };
                    let width = crossterm::terminal::size().map(|(w, _)| w.saturating_sub(1) as usize).unwrap_or(79);
                    let frame = if rematch_active {
                        wrap_rematch_frame(&frame, width)
                    } else {
                        frame.lines().map(|line| line.chars().take(width).collect::<String>()).collect::<Vec<_>>().join("\n")
                    };
                    let reorg_notice = reorg_notices.visible(now);
                    let correction_notice = correction_notice
                        .as_ref()
                        .filter(|(_, since)| now.saturating_duration_since(*since) < Duration::from_secs(3))
                        .map(|(text, _)| text.as_str());
                    let height = crossterm::terminal::size().map(|(_, h)| h).unwrap_or(25);
                    let count = if height >= 32 {
                        3
                    } else if height >= 28 {
                        2
                    } else {
                        1
                    };
                    let activity = current
                        .as_ref()
                        .map(|d| {
                            d.recent_transactions
                                .iter()
                                .rev()
                                .take(count)
                                .map(TransactionRecord::terminal_lines)
                                .collect::<Vec<_>>()
                                .join("\n")
                        })
                        .filter(|s| !s.is_empty());
                    // Keep correction details in the activity panel and reserve
                    // the alert for visible rewinds and substantial rollbacks.
                    let activity_notice = correction_notice.or_else(|| reorg_notice.filter(|(_, big)| !big).map(|(notice, _)| notice));
                    let activity = match activity_notice {
                        Some(notice) => Some(match activity {
                            Some(activity) => format!("{notice}\n{activity}"),
                            None => notice.to_owned(),
                        }),
                        None => activity,
                    };
                    let live =
                        current.as_ref().is_some_and(|d| d.ready && now.saturating_duration_since(d.observed) <= SNAPSHOT_LIFETIME);
                    let alert = rewind_notice
                        .visible(drawn.as_ref().map_or_else(|| clock.sample(now), |game| game.daa), live, now)
                        .or_else(|| reorg_notice.filter(|(_, big)| *big).map(|(notice, _)| notice));
                    let draw_started = Instant::now();
                    if terminal.draw_with_panels(&frame, activity.as_deref(), alert).is_err() {
                        quit.store(true, Ordering::Relaxed);
                        break;
                    }
                    if !leave_prompt {
                        drawn_game = drawn;
                    }
                    if let Some(runtime) = &runtime
                        && active_match
                        && (frame_gap >= Duration::from_millis(150) || frame_started.elapsed() >= Duration::from_millis(150))
                    {
                        let row = serde_json::json!({"type": "gameplay_render_slow", "observed_unix_ms": crate::node::client::now_ms(),
                            "frame_gap_ms": frame_gap.as_millis(), "render_ms": draw_started.duration_since(frame_started).as_millis(),
                            "terminal_ms": draw_started.elapsed().as_millis(), "buffer_daa": clock.reserve});
                        runtime.spawn_blocking(move || crate::node::rpc::startup::diagnostic(&row.to_string()));
                    }
                    if let Some((transaction, remaining)) = start_frame {
                        rendered_start = true;
                        crate::node::rpc::startup::diagnostic(
                            &serde_json::json!({"type":"startup_timing", "phase":"accepted_start_first_render",
                            "transaction":transaction, "observed_unix_ms":crate::node::client::now_ms(),
                            "elapsed_ms":first_live.map(|at| at.elapsed().as_millis() as u64),
                            "opening_countdown_daa":crate::engine::OPENING_DELAY_DAA,
                            "opening_remaining_daa":remaining, "rendering_buffer_daa":clock.reserve})
                            .to_string(),
                        );
                    }
                    std::thread::park_timeout(Duration::from_millis(33));
                }
            }));
        } else if interactive {
            std::thread::spawn(move || {
                for line in std::io::stdin().lock().lines() {
                    let Ok(line) = line else {
                        break;
                    };
                    let direction = match gameplay_line(&line) {
                        Some(GameplayCommand::Exit) => {
                            quit.store(true, Ordering::Relaxed);
                            break;
                        }
                        Some(GameplayCommand::Up) => -1,
                        Some(GameplayCommand::Down) => 1,
                        _ => continue,
                    };
                    let movement = Movement { direction, pressed: Instant::now() };
                    let mut preview = preview.lock().expect("preview mutex");
                    preview.push(movement.clone());
                    if send.send(movement.clone()).is_err() {
                        preview.discard(movement.pressed);
                        break;
                    }
                }
            });
        }
        Ok(frontend)
    }
    /// Publish Host only after the accepted-Lobby watcher has captured its cursor.
    /// Game reorgs invalidate the offer; callers must publish a fresh one afterward.
    pub fn offer_rematch(&self, offer: Option<RematchOffer>) {
        let mut shared = self.rematch.lock().expect("rematch mutex");
        if offer.is_none() {
            shared.request = None;
        }
        if shared.offer == offer {
            return;
        }
        shared.offer = offer;
        shared.revision = shared.revision.wrapping_add(1);
    }
    /// Called only after the host watcher authenticated a matching new guest Lobby.
    pub fn request_verified_host_rematch(&self) {
        if self.quit.load(Ordering::Relaxed) {
            return;
        }
        let mut shared = self.rematch.lock().expect("rematch mutex");
        if matches!(shared.offer, Some(RematchOffer::Host { .. })) && shared.request.is_none() {
            shared.request = Some(RematchRequest::Host);
        }
    }
    pub fn take_rematch_request(&self) -> Option<RematchRequest> {
        self.rematch.lock().expect("rematch mutex").request.take()
    }
    pub fn rematch_requested(&self) -> bool {
        self.rematch.lock().expect("rematch mutex").request.is_some()
    }
    pub async fn navigation_requested(&self) {
        self.navigation.notified().await;
    }
    pub fn update(&self, display: Display) {
        if let Some(latest) = &self.display {
            *latest.lock().expect("display mutex") = Some(display);
        }
    }
    pub fn movement_batch(&self, queue: &std::collections::VecDeque<Movement>) -> Vec<Movement> {
        self.preview.lock().expect("preview mutex").ready_movement_batch(queue, Instant::now())
    }
    /// Enqueue uses this same mutex. No key can enter between the final drain
    /// and the caller's cancellation/authorization or network handoff.
    pub fn with_inputs<R>(
        &self,
        queue: &mut std::collections::VecDeque<Movement>,
        commit: impl FnOnce(&mut InputPreview, &mut std::collections::VecDeque<Movement>) -> R,
    ) -> (R, Vec<Movement>) {
        let mut preview = self.preview.lock().expect("preview mutex");
        let received = self.input.try_iter().collect::<Vec<_>>();
        queue.extend(received.iter().cloned());
        queue.make_contiguous().sort_by_key(|movement| movement.pressed);
        (commit(&mut preview, queue), received)
    }
    pub fn cancel_unsent(
        &self,
        queue: &mut std::collections::VecDeque<Movement>,
        world: &World,
        side: i64,
        accepted: &[kaspa_consensus_core::Hash],
    ) {
        self.preview.lock().expect("preview mutex").cancel_unsent(queue, world, side, accepted);
    }
    /// Planning may remove unsent no-ops, but only the renderer acknowledges
    /// accepted previews when it has the matching accepted paddle state.
    pub fn prune_unsent(
        &self,
        queue: &mut std::collections::VecDeque<Movement>,
        world: &World,
        side: i64,
        accepted: &[kaspa_consensus_core::Hash],
    ) {
        let mut preview = self.preview.lock().expect("preview mutex");
        let before = queue.iter().map(|m| m.pressed).collect::<std::collections::BTreeSet<_>>();
        let mut planning = preview.clone();
        planning.cancel_unsent(queue, world, side, accepted);
        let remaining = queue.iter().map(|m| m.pressed).collect::<std::collections::BTreeSet<_>>();
        preview.inputs.retain(|i| i.issued || !before.contains(&i.movement.pressed) || remaining.contains(&i.movement.pressed));
    }
    pub fn submitted_movement(&self, movement: &Movement, txid: kaspa_consensus_core::Hash) {
        self.preview.lock().expect("preview mutex").submitted(movement.pressed, txid);
    }
    pub fn release_prepared(&self, txid: kaspa_consensus_core::Hash) {
        self.preview.lock().expect("preview mutex").release_prepared(txid);
    }
    pub fn discard_movement(&self, movement: &Movement) {
        self.preview.lock().expect("preview mutex").discard(movement.pressed);
    }
    pub fn restore_movement(&self, movement: &Movement, txid: kaspa_consensus_core::Hash) {
        let mut preview = self.preview.lock().expect("preview mutex");
        if !preview.inputs.iter().any(|input| input.movement.pressed == movement.pressed) {
            preview.push(movement.clone());
            preview.inputs.make_contiguous().sort_by_key(|input| input.movement.pressed);
        }
        preview.submitted(movement.pressed, txid);
    }
    pub fn requeue_movement(&self, movement: &Movement) {
        self.preview.lock().expect("preview mutex").requeue(movement);
    }
    pub fn clear_preview(&self) {
        let mut preview = self.preview.lock().expect("preview mutex");
        preview.clear();
        // Hold the same lock used when queuing a preview and its input, so old
        // channel entries cannot reappear as invisible movement after a reset.
        for _ in self.input.try_iter() {}
    }
    pub fn observe_clock(&self, sample: ClockSample) {
        self.set_clock_observation(Some(sample));
    }
    pub fn set_clock_observation(&self, sample: Option<ClockSample>) {
        self.set_clock_observation_with_rpc(sample, None);
    }
    pub fn set_clock_observation_with_rpc(&self, sample: Option<ClockSample>, rpc_finished_ms: Option<u64>) {
        *self.clock.lock().expect("clock mutex") = sample.map(|sample| (sample, rpc_finished_ms));
    }
    /// Runs concurrently with signing/funding/submission on the same RPC peer.
    /// It observes chain time only; accepted actors still come from replay.
    pub async fn follow_clock(&self, node: &super::node::rpc::Node, epoch: &std::cell::Cell<u64>) {
        loop {
            let before = epoch.get();
            if let Ok(info) = node.info().await
                && epoch.get() == before
            {
                self.observe_clock(ClockSample { epoch: before, source: 0, daa: info.virtual_daa_score, observed: Instant::now() });
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    /// Most recent observed score, useful to diagnose clock-feed stalls.
    pub fn latest_clock(&self) -> Option<ClockSample> {
        self.clock.lock().expect("clock mutex").map(|(sample, _)| sample)
    }
}

pub fn clock_matches(display: &Display, sample: &ClockSample, now: Instant) -> bool {
    display.ready
        && display.clock_epoch == sample.epoch
        && now.saturating_duration_since(display.observed) <= SNAPSHOT_LIFETIME
        && now.saturating_duration_since(sample.observed) <= Duration::from_secs(2)
}
impl Drop for Frontend {
    fn drop(&mut self) {
        self.quit.store(true, Ordering::Relaxed);
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            worker.thread().unpark();
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod reorg_notice_tests {
    use super::*;
    use crate::node::audit::Reaccepted;
    use kaspa_consensus_core::Hash;

    fn hash(n: u8) -> Hash {
        Hash::from_bytes([n; 32])
    }

    fn event(id: &str) -> ReorgEvent {
        ReorgEvent {
            version: 1,
            id: id.into(),
            observed_unix_ms: 0,
            game: hash(0),
            network: "testnet-10".into(),
            old_cursor: hash(1),
            new_cursor: hash(2),
            common_ancestor: Some(hash(3)),
            old_selected_daa: Some(100),
            common_ancestor_daa: Some(99),
            removed_daa_span: Some(1),
            removed_blocks: vec![hash(1)],
            added_blocks: vec![],
            removed_game_transactions: vec![],
            reaccepted: vec![],
            missing_game_transactions: vec![hash(4)],
            history_complete: true,
            discarded_local_inputs: 0,
            pending_local_transaction: None,
        }
    }

    #[test]
    fn rewind_banner_survives_catchup_and_quick_corrections() {
        let now = Instant::now();
        let mut notice = RewindNotice::default();
        assert_eq!(notice.visible(100, true, now), None);

        notice.start(100, now);
        let banner = notice.visible(99, true, now + Duration::from_secs(3));
        let screen = crate::terminal::ScreenFrame::compose("PONG", Some("Transaction activity"), banner, (80, 25));
        let row = screen.rows.last().unwrap();
        assert_eq!(row.text.trim_end(), "GAME REWIND - catching up");
        assert!(matches!(row.style, crate::terminal::RowStyle::Alert));
        assert_eq!(notice.visible(100, false, now + Duration::from_secs(4)), Some("GAME REWIND - catching up"));
        notice.start(90, now + Duration::from_secs(5));
        assert_eq!(notice.visible(95, true, now + Duration::from_secs(6)), Some("GAME REWIND - catching up"));
        assert_eq!(notice.visible(100, true, now + Duration::from_secs(6)), Some("GAME REWIND - timeline corrected"));
        assert_eq!(notice.visible(100, true, now + Duration::from_secs(7)), None);
    }

    #[test]
    fn quiet_vs_big_depends_on_distinct_game_actions_or_game_time() {
        let mut event = event("severity");
        event.removed_blocks = (0..100).map(hash).collect();
        event.removed_daa_span = Some(1_000);
        assert!(!event.is_big_game_rollback(), "global chain depth must not amplify the notice");
        event.reaccepted.push(Reaccepted { txid: hash(5), old_daa: Some(100), new_daa: 101 });
        assert!(!event.is_big_game_rollback(), "two affected game actions stay quiet");
        event.missing_game_transactions.push(hash(4));
        assert!(!event.is_big_game_rollback(), "duplicate transactions are not extra actions");
        event.missing_game_transactions.push(hash(6));
        assert!(event.is_big_game_rollback(), "three distinct lost/retimed actions are substantial");
        assert!(event.notice().starts_with("Game rollback:"));

        event.missing_game_transactions.clear();
        event.reaccepted[0].new_daa = 119;
        assert!(!event.is_big_game_rollback());
        event.reaccepted[0].new_daa = 120;
        assert!(event.is_big_game_rollback(), "20 DAA acceptance shift is substantial");
        event.reaccepted[0].new_daa = 80;
        assert!(event.is_big_game_rollback(), "earlier acceptance also shifts game time");
        event.reaccepted[0].new_daa = 100;
        assert!(!event.affects_game());
        let mut notices = ReorgNotices::default();
        notices.observe(Some(&event), Instant::now());
        assert!(notices.since.is_none(), "unchanged game acceptance stays silent");
    }

    #[test]
    fn quiet_and_big_notices_expire_at_two_seconds_without_snapshot_refresh() {
        let now = Instant::now();
        for big in [false, true] {
            let mut event = event("expiry");
            if big {
                event.missing_game_transactions.extend([hash(5), hash(6)]);
            }
            let mut notices = ReorgNotices::default();
            notices.observe(Some(&event), now);
            assert_eq!(notices.visible(now).unwrap().1, big);
            assert!(notices.visible(now).unwrap().0.starts_with(if big { "Game rollback:" } else { "Reorg:" }));
            let almost = now + Duration::from_millis(1999);
            notices.observe(Some(&event), almost);
            assert!(notices.visible(almost).is_some());
            let deadline = now + Duration::from_millis(2000);
            assert!(notices.visible(deadline).is_none());
            notices.observe(Some(&event), deadline);
            assert!(notices.visible(deadline).is_none(), "same cache snapshot must not restart expiry");
            notices.observe(None, deadline);
            notices.observe(Some(&event), deadline + Duration::from_secs(1));
            assert!(notices.visible(deadline + Duration::from_secs(1)).is_none(), "an old buffered event must stay expired");
        }
    }

    #[test]
    fn new_event_gets_its_own_window_but_dismissed_and_expired_ids_stay_seen() {
        let now = Instant::now();
        let first = event("first");
        let second = event("second");
        let mut notices = ReorgNotices::default();
        notices.observe(Some(&first), now);
        notices.dismiss();
        notices.observe(Some(&first), now + Duration::from_millis(1));
        assert!(notices.visible(now + Duration::from_millis(1)).is_none());
        let later = now + Duration::from_secs(3);
        notices.observe(Some(&second), later);
        assert!(notices.visible(later).is_some(), "a later new ID gets a fresh window");
        notices.observe(Some(&first), later + Duration::from_secs(1));
        assert!(notices.visible(later + Duration::from_millis(1999)).is_some());
        assert!(notices.visible(later + Duration::from_secs(2)).is_none(), "old IDs cannot renew the current notice");
        notices.observe(Some(&second), later + Duration::from_secs(2));
        assert!(notices.visible(later + Duration::from_secs(2)).is_none());
        notices.observe(Some(&first), later + Duration::from_secs(3));
        assert!(notices.visible(later + Duration::from_secs(3)).is_none(), "dismissed IDs stay suppressed after another event");
    }
}
