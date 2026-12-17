//! Menu/gameplay controls, result perspective, and persistent goal notices.

mod menu {

    use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
    use kaspa_pong::{
        engine::GameSpeed,
        menu::{self, Action, Prompt},
        node::invitations,
        terminal::{PromptKey, PromptKeyFilter},
    };
    use std::{
        io::{BufRead, Cursor, Write},
        process::{Command, Stdio},
        time::{Duration, Instant},
    };

    fn key(ch: char, kind: KeyEventKind) -> KeyEvent {
        KeyEvent::new_with_kind(KeyCode::Char(ch), KeyModifiers::NONE, kind)
    }

    fn host_code() -> String {
        let secret = secp256k1::SecretKey::from_slice(&[7; 32]).unwrap();
        let key = secp256k1::Keypair::from_secret_key(secp256k1::SECP256K1, &secret);
        let tag = invitations::new_rendezvous_tag(invitations::GameTerms {
            speed: GameSpeed::Medium,
            ball_count: 1,
            win_score: 3,
            stake_kas: 5,
        })
        .unwrap();
        invitations::rendezvous_code(&key.x_only_public_key().0.serialize(), &tag).unwrap()
    }

    #[test]
    fn top_menu_commits_options_and_quit_without_enter() {
        assert_eq!(menu::action_key(PromptKey::Character('1')), Some(Prompt::Selected(Action::Host)));
        assert_eq!(menu::action_key(PromptKey::Character('2')), Some(Prompt::Selected(Action::Join)));
        assert_eq!(menu::action_key(PromptKey::Character('3')), Some(Prompt::Selected(Action::Configure)));
        for key in [PromptKey::Character('q'), PromptKey::Character('Q'), PromptKey::Back] {
            assert_eq!(menu::action_key(key), Some(Prompt::Back));
        }
        assert_eq!(menu::action_key(PromptKey::Exit), Some(Prompt::Exit));
        for key in [PromptKey::Enter, PromptKey::Backspace] {
            assert_eq!(menu::action_key(key), None);
        }
    }

    #[test]
    fn game_code_text_requires_a_complete_checksummed_locator() {
        let code = host_code();
        let mut corrupted = code.clone();
        corrupted.pop();
        corrupted.push('!');
        let mut output = Vec::new();
        assert_eq!(menu::code(&mut Cursor::new(format!("\n1\nbad-code\n{corrupted}\n{code}\n")), &mut output).unwrap(), Some(code));
        assert!(String::from_utf8(output).unwrap().contains("Game code"));
    }

    #[test]
    fn game_code_prompt_cancels_or_reaches_eof_without_selecting_a_match() {
        for answer in ["q\n", "\u{1b}\n", "", "bad-code\n"] {
            assert_eq!(menu::code(&mut Cursor::new(answer), &mut Vec::new()).unwrap(), None);
        }
    }

    #[test]
    fn windows_press_repeats_cannot_cross_screens_or_choose_a_funded_offer() {
        let now = Instant::now();
        let mut keys = PromptKeyFilter::new(true);
        let first = keys.filter(key('2', KeyEventKind::Press), now, false).unwrap();
        assert_eq!(menu::action_key(first), Some(Prompt::Selected(Action::Join)));
        keys.begin_screen();
        for (millis, kind) in [(10, KeyEventKind::Press), (1000, KeyEventKind::Press), (1050, KeyEventKind::Repeat)] {
            assert_eq!(keys.filter(key('2', kind), now + Duration::from_millis(millis), false), None);
        }
        assert_eq!(keys.filter(key('2', KeyEventKind::Release), now + Duration::from_secs(2), false), None);
        let fresh = keys.filter(key('2', KeyEventKind::Press), now + Duration::from_secs(3), false).unwrap();
        assert_eq!(fresh, PromptKey::Character('2'));

        // Gameplay-to-menu q/Escape transitions are covered through the actual
        // gameplay decoder in controls::ignored_game_q_and_exit_escape_cannot_select_the_next_menu.
    }

    #[test]
    fn text_edits_allow_repeats_but_block_the_incoming_menu_key() {
        let now = Instant::now();
        let mut host = PromptKeyFilter::new(true);
        host.filter(key('1', KeyEventKind::Press), now, false);
        host.begin_screen();
        assert_eq!(host.filter(key('1', KeyEventKind::Press), now, true), None, "held Host must not enter the public key draft");
        host.filter(key('1', KeyEventKind::Release), now, true);
        assert_eq!(host.filter(key('1', KeyEventKind::Press), now, true), Some(PromptKey::Character('1')));
        let mut keys = PromptKeyFilter::new(true);
        keys.filter(key('p', KeyEventKind::Press), now, false);
        keys.begin_screen();
        assert_eq!(keys.filter(key('p', KeyEventKind::Press), now, true), None);
        keys.filter(key('p', KeyEventKind::Release), now, true);
        assert_eq!(keys.filter(key('r', KeyEventKind::Press), now, true), Some(PromptKey::Character('r')));
        assert_eq!(keys.filter(key('r', KeyEventKind::Press), now, true), Some(PromptKey::Character('r')));
        assert_eq!(keys.filter(key('r', KeyEventKind::Repeat), now, true), Some(PromptKey::Character('r')));
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(keys.filter(enter, now, true), Some(PromptKey::Enter));
        assert_eq!(keys.filter(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), now, true), Some(PromptKey::Back));
        assert_eq!(keys.filter(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL), now, true), Some(PromptKey::Exit));

        let mut legacy = PromptKeyFilter::new(false);
        legacy.filter(key('2', KeyEventKind::Press), now, false);
        legacy.begin_screen();
        for millis in [100, 600, 1200] {
            assert_eq!(legacy.filter(key('2', KeyEventKind::Press), now + Duration::from_millis(millis), false), None);
        }
        assert_eq!(
            legacy.filter(key('2', KeyEventKind::Press), now + Duration::from_millis(2000), false),
            Some(PromptKey::Character('2'))
        );
    }

    #[test]
    fn redirected_input_keeps_readline_codes_public_keys_and_eof() {
        let mut input = Cursor::new("join\nq\n");
        let settings = menu::GameSettings { speed: GameSpeed::Medium, ..Default::default() };
        assert_eq!(menu::action(&mut input, &mut Vec::new(), settings, 8).unwrap(), Some(Action::Join));
        let mut remaining = String::new();
        input.read_line(&mut remaining).unwrap();
        assert_eq!(remaining, "q\n", "readline consumes one complete answer");
        assert_eq!(menu::action(&mut Cursor::new(""), &mut Vec::new(), settings, 8).unwrap(), None);
        let dir = tempfile::tempdir().unwrap();
        let code = host_code();
        assert_eq!(menu::code(&mut Cursor::new(format!("{code}\n")), &mut Vec::new()).unwrap(), Some(code));
        assert_eq!(menu::opponent(&mut Cursor::new("q\n"), &mut Vec::new()).unwrap(), None);

        // Missing identity is rejected before any configuration, wallet or network
        // lookup, including with redirected input. Menu semantics are checked above.
        for answer in ["q\n", ""] {
            let mut child = Command::new(env!("CARGO_BIN_EXE_pong"))
                .current_dir(dir.path())
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child.stdin.take().unwrap().write_all(answer.as_bytes()).unwrap();
            let output = child.wait_with_output().unwrap();
            assert!(!output.status.success());
            assert!(String::from_utf8_lossy(&output.stderr).contains("select an explicit wallet"));
            assert!(!output.stdout.contains(&0x1b), "redirected output must not contain terminal controls");
        }
    }
}

mod controls {

    use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
    use kaspa_pong::{
        menu::{self, Prompt},
        terminal::{GameplayCommand, PromptKey, PromptKeyFilter, gameplay_key, gameplay_line},
    };
    use std::time::{Duration, Instant};

    fn key(code: KeyCode, kind: KeyEventKind) -> KeyEvent {
        KeyEvent::new_with_kind(code, KeyModifiers::NONE, kind)
    }

    #[test]
    fn only_escape_exits_gameplay_and_q_remains_a_menu_choice() {
        for ch in ['q', 'Q', '\u{3}', '\u{4}', '\u{1a}'] {
            for kind in [KeyEventKind::Press, KeyEventKind::Repeat, KeyEventKind::Release] {
                assert_eq!(gameplay_key(key(KeyCode::Char(ch), kind)), None);
            }
            assert_eq!(gameplay_line(&ch.to_string()), None);
        }
        for ch in ['c', 'd', 'z', 'q'] {
            assert_eq!(gameplay_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL)), None);
        }
        assert_eq!(gameplay_key(key(KeyCode::Esc, KeyEventKind::Press)), Some(GameplayCommand::Exit));
        assert_eq!(gameplay_key(key(KeyCode::Esc, KeyEventKind::Repeat)), None);
        assert_eq!(gameplay_key(key(KeyCode::Esc, KeyEventKind::Release)), None);
        assert_eq!(gameplay_line("\u{1b}\n"), Some(GameplayCommand::Exit));
        for ch in ['q', 'Q'] {
            assert_eq!(menu::action_key(PromptKey::Character(ch)), Some(Prompt::Back));
        }
    }

    #[test]
    fn movement_preserves_press_and_repeat_events_and_notice_dismissal() {
        let now = Instant::now();
        let mut keys = PromptKeyFilter::new(true);
        for (code, command) in [
            (KeyCode::Up, GameplayCommand::Up),
            (KeyCode::Char('w'), GameplayCommand::Up),
            (KeyCode::Down, GameplayCommand::Down),
            (KeyCode::Char('S'), GameplayCommand::Down),
        ] {
            for kind in [KeyEventKind::Press, KeyEventKind::Press, KeyEventKind::Repeat] {
                assert_eq!(keys.gameplay(key(code, kind), now), Some(command));
            }
            assert_eq!(keys.gameplay(key(code, KeyEventKind::Release), now), None);
        }
        assert_eq!(gameplay_line("up"), Some(GameplayCommand::Up));
        assert_eq!(gameplay_line("down"), Some(GameplayCommand::Down));
        assert_eq!(gameplay_key(key(KeyCode::Char('r'), KeyEventKind::Press)), Some(GameplayCommand::DismissNotice));
    }

    #[test]
    fn display_and_sound_toggles_ignore_held_key_repeats() {
        let now = Instant::now();
        for (letter, command) in [('m', GameplayCommand::ToggleSound), ('g', GameplayCommand::ToggleBigScores)] {
            let mut keys = PromptKeyFilter::new(true);
            let code = KeyCode::Char(letter);
            assert_eq!(keys.gameplay(key(code, KeyEventKind::Press), now), Some(command));
            for kind in [KeyEventKind::Press, KeyEventKind::Repeat] {
                assert_eq!(keys.gameplay(key(code, kind), now), None);
            }
            keys.gameplay(key(code, KeyEventKind::Release), now);
            assert_eq!(keys.gameplay(key(code, KeyEventKind::Press), now), Some(command));
            assert_eq!(gameplay_line(&letter.to_ascii_uppercase().to_string()), Some(command));
        }
    }

    #[test]
    fn ignored_game_q_and_exit_escape_cannot_select_the_next_menu() {
        let now = Instant::now();
        for code in [KeyCode::Char('q'), KeyCode::Esc] {
            let mut keys = PromptKeyFilter::new(true);
            let command = keys.gameplay(key(code, KeyEventKind::Press), now);
            assert_eq!(command, if code == KeyCode::Esc { Some(GameplayCommand::Exit) } else { None });
            keys.begin_screen();
            for kind in [KeyEventKind::Press, KeyEventKind::Repeat] {
                assert_eq!(keys.filter(key(code, kind), now + Duration::from_secs(1), false), None);
            }
            keys.filter(key(code, KeyEventKind::Release), now, false);
            let fresh = keys.filter(key(code, KeyEventKind::Press), now, false).unwrap();
            assert_eq!(menu::action_key(fresh), Some(Prompt::Back));
        }
    }

    #[test]
    fn incoming_menu_keys_require_release_before_gameplay_action() {
        let now = Instant::now();
        for (code, command) in [(KeyCode::Esc, GameplayCommand::Exit), (KeyCode::Char('w'), GameplayCommand::Up)] {
            let mut keys = PromptKeyFilter::new(true);
            keys.filter(key(code, KeyEventKind::Press), now, false);
            keys.begin_screen();
            assert_eq!(keys.gameplay(key(code, KeyEventKind::Press), now), None);
            assert_eq!(keys.gameplay(key(code, KeyEventKind::Repeat), now), None);
            assert_eq!(keys.gameplay(key(code, KeyEventKind::Release), now), None);
            assert_eq!(keys.gameplay(key(code, KeyEventKind::Press), now), Some(command));
        }
    }
}

mod results {

    use kaspa_pong::{
        ascii,
        engine::{DEFAULT_STAKE, Finish},
        network_ui::{self, Spending},
        terminal::ScreenFrame,
    };

    fn result(winner: i64, left_score: i64, right_score: i64) -> Finish {
        Finish { stake_per_player: DEFAULT_STAKE, win_score: 3, left_score, right_score, winner, end_daa: 200 }
    }

    fn render(result: &Finish, side: Option<i64>, status: &str, spending: Option<&Spending>) -> String {
        // Deliberately misleading title: outcome must use the explicit perspective.
        network_ui::completed_frame(result, side, "PONG | YOU: RIGHT", status, spending, "TKAS")
    }

    #[test]
    fn result_reason_uses_the_match_winning_target() {
        for target in [1, 3, 5, 6, 9] {
            let mut won = result(0, target, 0);
            won.win_score = target;
            assert!(render(&won, Some(0), "", None).contains("wins by score"));
            let mut timed_out = result(0, target - 1, 0);
            timed_out.win_score = target;
            assert!(render(&timed_out, Some(0), "", None).contains("timed out"));
        }
    }

    #[test]
    fn both_score_winners_and_losers_see_their_own_outcome() {
        for winner in 0..=1 {
            let result = if winner == 0 { result(winner, 3, 1) } else { result(winner, 1, 3) };
            let side_name = if winner == 0 { "LEFT" } else { "RIGHT" };
            for local in 0..=1 {
                let frame = render(&result, Some(local), "Projected result; on-chain finalization is still pending", None);
                let (expected, absent) = if local == winner { ("You won!", "You lost!") } else { ("You lost!", "You won!") };
                assert!(frame.contains(expected));
                assert!(!frame.contains(absent));
                assert!(frame.contains(&format!("{side_name} wins by score.")));
                assert!(!frame.contains("timeout") && !frame.contains("timed out"));
                assert!(frame.contains("Projected result; on-chain finalization is still pending"));
                assert!(!frame.contains("accepted on chain"));
                assert!(frame.contains("Your network fee total is unavailable"));
                assert!(!frame.contains("Observer:"));
                assert!(frame.contains("Total goals: 4") && frame.contains("End DAA: 200"));
            }
        }
    }

    #[test]
    fn timeout_messages_follow_the_recorded_winner_even_when_trailing_on_score() {
        for winner in 0..=1 {
            let result = if winner == 0 { result(winner, 0, 2) } else { result(winner, 2, 0) };
            let side_name = if winner == 0 { "LEFT" } else { "RIGHT" };
            let won = render(&result, Some(winner), "Result accepted. Payout pending.", None);
            let lost = render(&result, Some(1 - winner), "Result accepted. Payout pending.", None);
            assert!(won.contains("You won! Your opponent's response timed out."));
            assert!(lost.contains("You lost! Your response timed out."));
            for frame in [&won, &lost] {
                assert!(frame.contains(&format!("{side_name} wins.")));
                assert!(frame.contains("Total goals: 2"));
                assert!(frame.contains("Payout pending."));
                assert!(!frame.contains("Payout accepted"));
                assert!(frame.contains("Winner pot: 10 KAS."));
                assert!(!frame.contains("collateral"));
            }
        }
    }

    #[test]
    fn observers_and_generic_ascii_results_are_neutral() {
        for winner in 0..=1 {
            let side_name = if winner == 0 { "LEFT" } else { "RIGHT" };
            let scored = if winner == 0 { result(winner, 3, 1) } else { result(winner, 1, 3) };
            let timeout = result(winner, 1, 1);
            for (result, expected) in
                [(&scored, format!("{side_name} wins by score.")), (&timeout, format!("{side_name} wins by response timeout."))]
            {
                for frame in [render(result, None, "", None), ascii::completed(result, "PONG", "", "Esc quits.")] {
                    assert!(frame.contains(&expected));
                    assert!(!frame.contains("You won") && !frame.contains("You lost"));
                    assert!(!frame.contains("Your response") && !frame.contains("Your opponent"));
                }
            }
        }
        assert!(render(&result(0, 3, 1), None, "", None).contains("Observer: no personal fee total"));
        let spending = Spending { paid: 100_000_000, pending: 0, complete: true };
        let observer = render(&result(0, 3, 1), None, "", Some(&spending));
        assert!(observer.contains("Observer: no personal fee total"));
        assert!(!observer.contains("Your game network fees paid:"));
        let invalid_side = render(&result(0, 3, 1), Some(2), "", None);
        assert!(!invalid_side.contains("You won") && !invalid_side.contains("You lost"));
    }

    #[test]
    fn invalid_winner_results_do_not_award_a_personal_win_or_loss() {
        for side in [Some(0), Some(1), None] {
            // The protocol currently has no draw variant. A winnerless generic
            // result must still render neutrally, without inventing a payout.
            let draw = render(&result(-2, 1, 1), side, "", None);
            assert!(draw.contains("Draw. No winner recorded."));
            assert!(draw.contains("No payout allocation recorded."));
            let unknown = render(&result(2, 2, 1), side, "", None);
            assert!(unknown.contains("No winner recorded."));
            for frame in [&draw, &unknown] {
                assert!(!frame.contains("You won") && !frame.contains("You lost"));
                assert!(!frame.contains("Winner pot:") && !frame.contains("timed out"));
            }
        }
    }

    #[test]
    fn fees_settlement_and_escape_help_remain_visible_with_diagnostic_panels() {
        let result = result(0, 0, 2);
        let spending = Spending { paid: 123_456_789, pending: 34_567, complete: true };
        for side in [Some(0), Some(1)] {
            for status in [
                "Projected result; on-chain finalization is still pending",
                "Result accepted. Payout pending.",
                "Payout accepted on chain.",
            ] {
                let frame = render(&result, side, status, Some(&spending));
                let screen = ScreenFrame::compose(
                    &frame,
                    Some("ACCEPTED ACTION\ntxid"),
                    Some("REORG OCCURRED\nbranch changed\nR acknowledges"),
                    (80, 25),
                );
                let visible = screen.rows.iter().map(|row| row.text.as_str()).collect::<Vec<_>>().join("\n");
                for expected in [
                    if side == Some(0) { "You won!" } else { "You lost!" },
                    "Your game network fees paid: 1.23456789 TKAS",
                    "Pending fees (not spent yet): 0.00034567 TKAS",
                    "Winner pot: 10 KAS.",
                    "Game fees exclude stakes and reusable queue creation.",
                    "Esc: main menu.",
                    status,
                ] {
                    assert!(visible.contains(expected), "missing {expected:?} in {visible}");
                }
                assert!(!visible.contains("q:") && !visible.contains("Q:"));
                if !status.starts_with("Payout") {
                    assert!(!visible.contains("Payout accepted"));
                }
            }
        }
        let partial = Spending { complete: false, ..spending };
        assert!(render(&result, Some(0), "", Some(&partial)).contains("Known game fees paid (partial history): 1.23456789 TKAS"));
    }
}

mod goal_notices {
    use kaspa_consensus_core::{
        Hash,
        tx::{ScriptPublicKey, TransactionOutpoint, UtxoEntry},
    };
    use kaspa_pong::{
        ascii::{CourtEffects, CourtPresentation, GOAL_NOTICE_HOLD, GoalVisual, court_frame_with_presentation},
        engine::*,
    };
    use std::time::{Duration, Instant};

    fn fixture(post: i64) -> Snapshot {
        let mut world = World::opening(vec![], vec![]);
        world.started = true;
        world.clock = 100;
        world.serve_until = 100;
        world.launch_epoch = 127;
        world.ball_x = if post == 0 { LEFT_CONTACT_X + 1 } else { RIGHT_CONTACT_X - 1 };
        world.ball_vx = if post == 0 { -1 } else { 1 };
        world.ball_y = 6;
        let queues = empty_queues(&world.left, &world.right);
        let outpoint = TransactionOutpoint::new(Hash::from_bytes([0; 32]), 0);
        let utxo = UtxoEntry::new(1, ScriptPublicKey::new(0, Default::default()), 100, false, None);
        Snapshot {
            court: Cell { outpoint, utxo: utxo.clone(), state: world },
            players: std::array::from_fn(|i| Cell { outpoint, utxo: utxo.clone(), state: queues[i].clone() }),
        }
    }

    fn observe(effects: &mut CourtEffects, snapshot: &Snapshot, daa: u64, now: Instant) {
        effects.observe(snapshot, &project(snapshot, daa).unwrap().world, daa, now);
    }

    fn paint(effects: &mut CourtEffects, snapshot: &Snapshot, daa: u64, now: Instant) -> String {
        observe(effects, snapshot, daa, now);
        court_frame_with_presentation(
            snapshot,
            daa,
            "STATUS RETAINED",
            "PONG",
            "Esc: menu",
            "footer",
            CourtPresentation { impact: effects.sample(daa, 0.0, now), goal_notice: effects.goal_notice(now), ..Default::default() },
        )
        .unwrap()
    }

    fn ball(frame: &str) -> Vec<(usize, usize, char)> {
        frame
            .lines()
            .skip(4)
            .take(16)
            .enumerate()
            .flat_map(|(row, line)| {
                line.chars()
                    .enumerate()
                    .filter_map(move |(column, ch)| kaspa_pong::ascii::ball_dots(ch).is_some().then_some((row, column, ch)))
            })
            .collect()
    }

    #[test]
    fn goal_highlight_reflects_at_the_wall_before_reaching_either_screen_edge() {
        for post in 0..=1 {
            for (start, slope, expected) in [(30.0, 2, 28.82), (1.0, -2, 2.18)] {
                let flight = GoalVisual {
                    x: if post == 0 { LEFT_CONTACT_X } else { RIGHT_CONTACT_X } as f64,
                    y: start,
                    vx: if post == 0 { -2 } else { 2 },
                    vy: slope,
                    tick_daa: DEFAULT_BALL_TICK_DAA,
                };
                // At 58 columns the sprite origin travels six screen dots to the
                // edge, at 200/53 dots per tick: 1.59 ticks, including a wall bounce.
                assert!((flight.crossing_y(58, post) - expected).abs() < 1e-9);
                for columns in [32, 80, 128] {
                    let y = flight.crossing_y(columns, post);
                    assert!((0.0..=31.0).contains(&y));
                    assert!(if slope > 0 { y < start } else { y > start });
                }
            }
        }
    }

    #[test]
    fn angled_goal_highlight_tracks_the_border_intersection_not_paddle_height() {
        let now = Instant::now();
        for post in 0..=1 {
            let mut s = fixture(post);
            s.court.state.ball_vy = 3;
            let mut effects = CourtEffects::default();
            observe(&mut effects, &s, 106, now);
            observe(&mut effects, &s, 107, now);
            let notice = effects.goal_notice(now).unwrap();
            let flight = notice.flight.unwrap();
            for columns in [32, 58, 80, 128] {
                let y = flight.crossing_y(columns, post);
                assert!((y - notice.y.unwrap()).abs() > 1.0, "angled goal must extend beyond the paddle plane");
                let frame = court_frame_with_presentation(
                    &s,
                    108,
                    "",
                    "",
                    "",
                    "",
                    CourtPresentation {
                        columns,
                        impact: effects.sample(108, 0.0, now),
                        goal_notice: Some(notice),
                        ..Default::default()
                    },
                )
                .unwrap();
                let row = (y / 2.0).floor() as i64;
                for (at, line) in frame.lines().skip(4).take(16).enumerate() {
                    let highlighted = if post == 0 { line.starts_with('║') } else { line.ends_with('║') };
                    assert_eq!(highlighted, (at as i64 - row).abs() <= 1);
                }
            }
        }
    }

    #[test]
    fn skipped_goal_and_serve_keep_notice_three_seconds_without_resurrecting_exit() {
        let now = Instant::now();
        for post in 0..=1 {
            let s = fixture(post);
            let mut effects = CourtEffects::default();
            let mut baseline = s.clone();
            baseline.court.state.clock = 180;
            baseline.court.state.serve_until = 180;
            baseline.court.state.ball_x = CENTER_X;
            baseline.court.utxo.block_daa_score = 180;
            observe(&mut effects, &baseline, 180, now);
            // A newly accepted checkpoint can already be past the entire pause.
            let mut checkpoint = s.clone();
            checkpoint.court.state = project(&s, 128).unwrap().world;
            checkpoint.court.utxo.block_daa_score = 128;
            let observed = now + Duration::from_secs(20);
            let plain = court_frame_with_presentation(&checkpoint, 200, "", "", "", "", CourtPresentation::default()).unwrap();
            for age in [0, 500, 2999, 3000, 8000] {
                let frame = paint(&mut effects, &checkpoint, 200, observed + Duration::from_millis(age));
                assert_eq!(ball(&frame), ball(&plain), "notice cannot move the resumed ball");
                assert!(effects.sample(200, 0.0, observed).is_none());
                let visible = age < 3000;
                assert_eq!(frame.contains(if post == 0 { "RIGHT SCORES!" } else { "LEFT SCORES!" }), visible);
                for row in frame.lines().skip(4).take(16) {
                    assert_eq!(if post == 0 { row.starts_with('║') } else { row.ends_with('║') }, visible);
                    assert!(!if post == 0 { row.ends_with('║') } else { row.starts_with('║') });
                }
                assert_eq!(frame.lines().count(), 24);
                assert!(frame.lines().last().unwrap().contains("STATUS RETAINED"));
            }
            assert_eq!(project(&checkpoint, 128).unwrap().world.serve_until, 127);
        }
    }

    #[test]
    fn initial_load_reset_and_exact_goal_replay_do_not_notify() {
        let now = Instant::now();
        let s = fixture(0);
        let mut effects = CourtEffects::default();
        observe(&mut effects, &s, 110, now);
        assert!(effects.goal_notice(now).is_none(), "already-scored first frame is a baseline");
        assert!(effects.sample(110, 0.0, now).is_none());
        effects.reset_timeline();
        observe(&mut effects, &s, 106, now);
        observe(&mut effects, &s, 107, now);
        assert!(effects.goal_notice(now).is_none(), "same score and goal DAA must not replay");

        let mut effects = CourtEffects::default();
        observe(&mut effects, &s, 106, now);
        observe(&mut effects, &s, 107, now);
        assert!(effects.goal_notice(now).is_some());
        observe(&mut effects, &s, 100, now);
        assert!(effects.goal_notice(now).is_none(), "DAA rewind clears contradicted paint");
        observe(&mut effects, &s, 107, now);
        assert!(effects.goal_notice(now).is_none());
        effects.reset_timeline();
        observe(&mut effects, &s, 110, now);
        assert!(effects.goal_notice(now).is_none(), "epoch reset also establishes a baseline");
    }

    #[test]
    fn late_paddle_correction_clears_notice_but_different_later_goal_at_same_score_notifies() {
        let now = Instant::now();
        let s = fixture(0);
        let mut effects = CourtEffects::default();
        observe(&mut effects, &s, 106, now);
        observe(&mut effects, &s, 107, now);
        let notice = effects.goal_notice(now).unwrap();
        assert_eq!(notice.post, 0);
        assert_eq!(notice.y, Some(6.0), "retain known goal height");

        // Simulate a validated contact correction at the same playback DAA/epoch.
        let mut corrected = s.clone();
        corrected.court.state = project(&s, 107).unwrap().world;
        corrected.court.state.right_score = 0;
        corrected.court.state.serve_until = 100;
        corrected.court.state.ball_x = LEFT_CONTACT_X;
        corrected.court.state.ball_vx = 1;
        observe(&mut effects, &corrected, 107, now);
        assert!(effects.goal_notice(now).is_none());
        assert!(effects.sample(107, 0.0, now).is_none());

        // A different flight scores at 207, reaching the same 0-1 scoreboard.
        let mut later = s.clone();
        later.court.state.clock = 200;
        later.court.state.serve_until = 200;
        later.court.utxo.block_daa_score = 200;
        observe(&mut effects, &later, 206, now);
        observe(&mut effects, &later, 207, now);
        assert_eq!(effects.goal_notice(now).unwrap().post, 0);
        assert!(effects.goal_notice(now + GOAL_NOTICE_HOLD).is_none());
        observe(&mut effects, &later, 207, now + GOAL_NOTICE_HOLD);
        assert!(effects.goal_notice(now + GOAL_NOTICE_HOLD).is_none(), "cached goal cannot renew");
    }

    #[test]
    fn queued_goals_receive_their_own_visible_time() {
        let now = Instant::now();
        let s = fixture(0);
        let mut effects = CourtEffects::default();
        observe(&mut effects, &s, 106, now);
        observe(&mut effects, &s, 107, now);
        let first = effects.goal_notice(now).unwrap();
        let mut next = fixture(1);
        next.court.state.clock = 200;
        next.court.state.serve_until = 200;
        next.court.state.right_score = 1;
        next.court.utxo.block_daa_score = 200;
        observe(&mut effects, &next, 207, now + Duration::from_millis(10));
        let held = effects.goal_notice(now + Duration::from_millis(2999)).unwrap();
        assert_eq!((held.post, held.y, held.flight), (first.post, first.y, first.flight));
        assert_eq!(effects.goal_notice(now + GOAL_NOTICE_HOLD).unwrap().post, 1);
        assert!(effects.goal_notice(now + Duration::from_millis(5999)).is_some());
        assert!(effects.goal_notice(now + Duration::from_secs(6)).is_none());
    }

    #[test]
    fn cosmetic_ripple_spreads_from_goal_edge_and_fades_without_moving_ball() {
        let now = Instant::now();
        for post in 0..=1 {
            let s = fixture(post);
            let mut effects = CourtEffects::default();
            observe(&mut effects, &s, 106, now);
            let first = paint(&mut effects, &s, 107, now);
            let later = paint(&mut effects, &s, 107, now + Duration::from_millis(200));
            let settled = paint(&mut effects, &s, 107, now + Duration::from_millis(700));
            let waves = |frame: &str| {
                frame
                    .lines()
                    .skip(4)
                    .take(16)
                    .enumerate()
                    .filter_map(|(row, line)| {
                        let ch = if post == 0 { line.chars().next() } else { line.chars().last() };
                        matches!(ch, Some('╏' | '┊')).then_some(row)
                    })
                    .collect::<Vec<_>>()
            };
            assert!(!waves(&first).is_empty());
            assert_ne!(waves(&first), waves(&later));
            assert!(waves(&settled).is_empty());
            assert!(settled.contains("SCORES!"), "notice outlives the short ripple");
            assert_eq!(ball(&first), ball(&later), "ripple age cannot advance the ball");
        }
    }

    #[test]
    fn cosmetic_contact_bursts_are_cyan_brief_and_leave_ball_pixels_intact() {
        use crossterm::style::Color;
        use kaspa_pong::{
            ascii::{ImpactKind, ImpactVisual},
            terminal::court_cell,
        };
        assert_eq!(court_cell('✧'), ('✧', Color::Cyan));
        assert_eq!(court_cell('·'), ('·', Color::DarkCyan));
        assert_eq!(court_cell('╏'), ('|', Color::Green));
        assert_eq!(court_cell('┊'), ('|', Color::DarkGreen));
        for side in 0..=1 {
            let s = fixture(side);
            let draw = |age, enabled| {
                court_frame_with_presentation(
                    &s,
                    100,
                    "",
                    "PONG",
                    "",
                    "",
                    CourtPresentation {
                        sparkles: enabled,
                        impact: Some(ImpactVisual {
                            kind: ImpactKind::Paddle(side),
                            x: if side == 0 { LEFT_CONTACT_X } else { RIGHT_CONTACT_X } as f64,
                            y: 16.0,
                            age,
                            flight: None,
                        }),
                        ..Default::default()
                    },
                )
                .unwrap()
            };
            assert!(draw(0.05, true).contains('✧'));
            assert!(draw(0.20, true).contains('·'));
            assert!(!draw(0.30, true).chars().any(|c| ['✧', '·'].contains(&c)));
            assert_eq!(ball(&draw(0.05, true)), ball(&draw(0.05, false)));
        }
    }

    #[test]
    fn rapid_settlement_retains_notice_after_sprite_expires_and_timeout_fabricates_none() {
        let now = Instant::now();
        let mut s = fixture(0);
        s.court.state.right_score = WIN_SCORE - 1;
        let result = project(&s, 107).unwrap().world.result();
        let mut effects = CourtEffects::default();
        observe(&mut effects, &s, 106, now);
        for age in [0, 2000, 2999, 3000] {
            let frame = effects.finished_frame(&result, "PONG", "status", "footer", 58, now + Duration::from_millis(age)).unwrap();
            assert_eq!(frame.contains("RIGHT SCORES!"), age < 3000);
            if age >= 2000 {
                assert!(ball(&frame).is_empty());
            }
        }
        let mut initial_finished = CourtEffects::default();
        assert!(initial_finished.finished_frame(&result, "", "", "", 58, now).is_none());
        assert!(initial_finished.goal_notice(now).is_none());

        let mut timeout = s.court.state.result();
        timeout.end_daa = 300;
        let mut effects = CourtEffects::default();
        observe(&mut effects, &s, 106, now);
        effects.finished_frame(&timeout, "", "", "", 58, now);
        assert!(effects.goal_notice(now).is_none(), "timeout with unchanged score is not a goal");
    }
}

mod approval_and_rematch {
    use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
    use kaspa_pong::{
        engine::{DEFAULT_STAKE, Finish, GameSpeed},
        network_ui::{self, Display, Frontend, RematchControls, RematchOffer, RematchRequest, Spending},
        node::{invitations, tracker::Stage},
        terminal::{PromptKey, PromptKeyFilter, RowStyle, ScreenFrame},
    };
    use std::{
        collections::VecDeque,
        time::{Duration, Instant},
    };

    fn result() -> Finish {
        Finish { stake_per_player: DEFAULT_STAKE, win_score: 3, left_score: 3, right_score: 1, winner: 0, end_daa: 200 }
    }
    fn display() -> Display {
        Display {
            stage: Stage::Reclaimed(result()),
            daa: 200,
            ready: true,
            observed: Instant::now(),
            clock_epoch: 0,
            pending: 0,
            payout_submitted: false,
            accepted_previews: vec![],
            queued: 0,
            spending: Some(Spending { paid: 123, pending: 0, complete: true }),
            reorgs: 0,
            status: String::new(),
            last_reorg: None,
            recent_transactions: VecDeque::new(),
            settlement_hint: None,
            lobby_hint: None,
            contact_deadline: None,
            contact_status: None,
        }
    }
    fn live_stage(ended: bool) -> Stage {
        use kaspa_consensus_core::{
            Hash,
            tx::{ScriptPublicKey, TransactionOutpoint, UtxoEntry},
        };
        use kaspa_pong::engine::{Cell, Snapshot, World, empty_queues};
        let mut world = World::opening(vec![], vec![]);
        world.left_score = if ended { world.win_score } else { 0 };
        let queues = empty_queues(&world.left, &world.right);
        let outpoint = TransactionOutpoint::new(Hash::from_bytes([0; 32]), 0);
        let utxo = UtxoEntry::new(1, ScriptPublicKey::new(0, Default::default()), 100, false, None);
        Stage::Live(Snapshot {
            court: Cell { outpoint, utxo: utxo.clone(), state: world },
            players: std::array::from_fn(|i| Cell { outpoint, utxo: utxo.clone(), state: queues[i].clone() }),
        })
    }
    fn collecting_stage() -> Stage {
        use kaspa_pong::engine::{Cell, Collecting, Collection};
        let Stage::Live(snapshot) = live_stage(true) else { unreachable!() };
        Stage::Collecting(Collecting {
            collector: Cell {
                outpoint: snapshot.court.outpoint,
                utxo: snapshot.court.utxo,
                state: Collection { left: vec![], right: vec![], finish: result() },
            },
            players: snapshot.players,
        })
    }
    fn code() -> String {
        let secret = secp256k1::SecretKey::from_slice(&[7; 32]).unwrap();
        let key = secp256k1::Keypair::from_secret_key(secp256k1::SECP256K1, &secret);
        let tag = invitations::new_rendezvous_tag(invitations::GameTerms {
            speed: GameSpeed::Medium,
            ball_count: 1,
            win_score: 3,
            stake_kas: 5,
        })
        .unwrap();
        invitations::rendezvous_code(&key.x_only_public_key().0.serialize(), &tag).unwrap()
    }
    fn enter(kind: KeyEventKind) -> KeyEvent {
        KeyEvent::new_with_kind(KeyCode::Enter, KeyModifiers::NONE, kind)
    }
    #[test]
    fn payout_messages_distinguish_pending_submitted_and_accepted() {
        assert_eq!(network_ui::payout_status(&collecting_stage(), false), "Result accepted. Payout pending.");
        assert_eq!(network_ui::payout_status(&collecting_stage(), true), "Payout submitted; waiting for chain acceptance.");
        for submitted in [false, true] {
            assert_eq!(network_ui::payout_status(&Stage::Reclaimed(result()), submitted), "Payout accepted on chain.");
        }
    }
    #[test]
    fn approval_requires_fresh_enter_and_retains_review_during_preparation() {
        assert_eq!(network_ui::DEFAULT_AUTO_ACCEPT_SECONDS, 5);
        let now = Instant::now();
        let mut keys = PromptKeyFilter::new(true);
        keys.filter(enter(KeyEventKind::Press), now, false); // code-entry Enter
        keys.begin_screen();
        for kind in [KeyEventKind::Press, KeyEventKind::Repeat, KeyEventKind::Release] {
            assert_eq!(keys.filter(enter(kind), now + Duration::from_secs(1), false), None);
        }
        let fresh = keys.filter(enter(KeyEventKind::Press), now + Duration::from_secs(2), false).unwrap();
        assert_eq!(network_ui::review_key(fresh), Some(true));
        assert_eq!(network_ui::review_decision(PromptKey::Enter, false), None);
        assert_eq!(network_ui::review_decision(PromptKey::Back, false), Some(false));
        assert_eq!(network_ui::review_decision(PromptKey::Enter, true), Some(true));
        keys.begin_screen(); // transaction-ready transition blocks an earlier held Enter
        assert_eq!(keys.filter(enter(KeyEventKind::Repeat), now + Duration::from_secs(3), false), None);
        for status in ["Reading node", "Preparing stake"] {
            let frame = network_ui::review_frame("Welcome: decoded game terms", status, false, false, None);
            assert!(frame.contains("Welcome: decoded game terms"));
            assert!(frame.contains(status));
            assert!(frame.contains("Wait for confirmation"));
            assert!(frame.find("decoded game terms").unwrap() < frame.find(status).unwrap());
        }
        let ready = network_ui::review_frame("Welcome: decoded game terms", "Network fee: 0.01 KAS", false, true, None);
        let screen = ScreenFrame::compose(&ready, None, None, (80, 25));
        assert!(
            screen.rows[..5]
                .iter()
                .any(|row| row.style == RowStyle::Action && row.text.contains("Enter: join and lock the shown stake"))
        );
        let confirmed = network_ui::review_frame("Welcome: decoded game terms", "Submitting", true, true, None);
        assert!(!confirmed.contains("PRESS ENTER"));
    }
    #[test]
    fn approval_cancel_eof_and_nonblank_lines_reject() {
        for key in [PromptKey::Back, PromptKey::Exit, PromptKey::Character('q'), PromptKey::Character('Q')] {
            assert_eq!(network_ui::review_key(key), Some(false));
        }
        assert_eq!(network_ui::review_key(PromptKey::Character('y')), None);
        for line in ["", "q\n", "yes\n", " \n", "\u{1b}\n", "\r", "\nextra"] {
            assert!(!network_ui::review_line(line));
        }
        for line in ["\n", "\r\n"] {
            assert!(network_ui::review_line(line));
        }
    }
    #[test]
    fn rematch_stays_available_from_accepted_result_through_background_settlement() {
        let mut d = display();
        let host = RematchOffer::Host { code: code(), summary: "5 KAS".into() };
        let mut controls = RematchControls::default();
        for (index, stage) in [live_stage(true), collecting_stage(), Stage::Reclaimed(result())].into_iter().enumerate() {
            d.ready = false;
            d.pending = 3;
            d.observed = Instant::now() - Duration::from_secs(60);
            d.stage = stage;
            assert!(network_ui::rematch_usable(&d));
            assert_eq!(controls.sync(Some(&host), true, 1), index == 0, "settlement must not restart the prompt");
            assert_eq!(controls.key(PromptKey::Enter), Some(RematchRequest::Host));
        }
        for stage in [live_stage(false), Stage::AwaitingLobby, Stage::Cancelled] {
            d.stage = stage;
            assert!(!network_ui::rematch_usable(&d));
        }
        controls.sync(None, true, 2);
        assert_eq!(controls.key(PromptKey::Enter), None);
    }
    #[test]
    fn guest_draft_survives_old_completion_timestamps_and_pending_payouts() {
        let mut d = display();
        d.stage = collecting_stage();
        let mut controls = RematchControls::default();
        controls.sync(Some(&RematchOffer::Guest), true, 1);
        let code = code();
        for ch in code.chars() {
            controls.key(PromptKey::Character(ch));
        }
        for seconds in [0, 2, 30, 120] {
            d.observed = Instant::now() - Duration::from_secs(seconds);
            d.ready = seconds == 0;
            d.pending = usize::from(seconds != 0);
            assert!(network_ui::rematch_usable(&d));
            assert!(!controls.sync(Some(&RematchOffer::Guest), true, 1));
            assert!(controls.text().contains(&code));
        }
        assert_eq!(controls.key(PromptKey::Enter), Some(RematchRequest::Join(code)));
    }
    #[test]
    fn choosing_rematch_keeps_settlement_running_until_the_payout_completes() {
        assert!(!network_ui::rematch_payout_complete(&live_stage(true), false));
        assert!(!network_ui::rematch_payout_complete(&collecting_stage(), false));
        let paid = Stage::Reclaimed(result());
        assert!(!network_ui::rematch_payout_complete(&paid, true));
        assert!(network_ui::rematch_payout_complete(&paid, false));
    }
    #[test]
    fn held_enter_cannot_start_rematch_on_control_entry() {
        let now = Instant::now();
        let mut keys = PromptKeyFilter::new(true);
        keys.filter(enter(KeyEventKind::Press), now, true);
        let mut controls = RematchControls::default();
        let host = RematchOffer::Host { code: code(), summary: "5 KAS".into() };
        assert!(controls.sync(Some(&host), true, 1));
        keys.begin_screen();
        for kind in [KeyEventKind::Press, KeyEventKind::Repeat, KeyEventKind::Release] {
            assert_eq!(keys.filter(enter(kind), now, false), None);
        }
        let key = keys.filter(enter(KeyEventKind::Press), now, false).unwrap();
        assert_eq!(controls.key(key), Some(RematchRequest::Host));
    }
    #[test]
    fn guest_invalid_code_stays_on_completion_and_valid_code_requests_review() {
        let mut controls = RematchControls::default();
        controls.sync(Some(&RematchOffer::Guest), true, 1);
        assert!(controls.text().contains("Paste rematch code, then Enter"));
        for ch in "bad-code".chars() {
            assert_eq!(controls.key(PromptKey::Character(ch)), None);
        }
        assert_eq!(controls.key(PromptKey::Enter), None);
        assert!(controls.text().contains("Invalid game code"));
        for _ in "bad-code".chars() {
            controls.key(PromptKey::Backspace);
        }
        let code = code();
        for ch in code.chars() {
            controls.key(PromptKey::Character(ch));
        }
        assert_eq!(controls.key(PromptKey::Enter), Some(RematchRequest::Join(code)));
    }
    #[test]
    fn rematch_draft_resets_on_reorg_withdrawal_and_loss_of_readiness() {
        let mut controls = RematchControls::default();
        for reason in 0..3 {
            controls.sync(Some(&RematchOffer::Guest), true, 1);
            controls.key(PromptKey::Character('x'));
            match reason {
                0 => {
                    controls.sync(None, false, 2);
                } // reorg invalidates offer
                1 => {
                    controls.sync(None, true, 2);
                } // withdrawal
                _ => {
                    controls.sync(Some(&RematchOffer::Guest), false, 1);
                }
            }
            assert!(controls.text().is_empty());
            assert_eq!(controls.key(PromptKey::Enter), None);
            assert!(controls.sync(Some(&RematchOffer::Guest), true, 3));
            assert_eq!(controls.key(PromptKey::Enter), None, "old draft cannot survive");
            assert!(!controls.text().contains("\nx\n"));
        }
    }
    #[test]
    fn host_offer_and_code_fit_completion_with_panels_at_80_by_25() {
        let code = code();
        let mut controls = RematchControls::default();
        controls.sync(Some(&RematchOffer::Host { code: code.clone(), summary: "Medium; 3 goals; 5 KAS".into() }), true, 1);
        let d = display();
        for (status, requested, height) in [
            ("Payout accepted on chain.", false, 25),
            ("Game complete. Payout processing continues in the background.", true, 25),
            ("Payout accepted on chain.", false, 40),
        ] {
            let completed = network_ui::completed_frame(&result(), Some(0), "PONG", status, d.spending.as_ref(), "TKAS");
            let frame = network_ui::wrap_rematch_frame(&network_ui::rematch_frame(&completed, &controls, requested), 79);
            let screen = ScreenFrame::compose(
                &frame,
                Some("ACCEPTED ACTION\ntxid"),
                Some("REORG OCCURRED\nbranch changed\nR acknowledges"),
                (80, height),
            );
            let visible = screen.rows.iter().map(|r| r.text.as_str()).collect::<Vec<_>>().join("\n");
            for expected in [code.as_str(), "You won!", "Your game network fees paid", status] {
                assert!(visible.contains(expected), "missing {expected:?} in {visible}");
            }
            if requested {
                assert!(visible.contains("REMATCH SELECTED - PLEASE WAIT"));
                assert!(!visible.contains("PRESS ENTER"));
            } else {
                assert!(
                    screen.rows[height as usize - 12..height as usize - 5]
                        .iter()
                        .any(|row| row.style == RowStyle::Action && row.text.contains("Enter: wait for rematch"))
                );
                assert!(visible.contains("Esc: main menu"));
            }
            assert!(screen.rows.iter().any(|row| row.style == RowStyle::GameCode && row.text.contains(&code)));
            assert!(visible.find("You won!").unwrap() < visible.find("CODE:").unwrap());
        }
        let wrapped = network_ui::wrap_rematch_frame(&"x".repeat(160), 79);
        assert_eq!(wrapped.lines().collect::<String>(), "x".repeat(160));
        assert!(wrapped.lines().all(|line| line.len() <= 79));
    }
    #[test]
    fn only_verified_host_requests_start_automatically_and_paste_batch_keeps_the_code() {
        let ui = Frontend::new(false, false, 1, "testnet", std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true))).unwrap();
        ui.request_verified_host_rematch();
        assert_eq!(ui.take_rematch_request(), None);
        ui.offer_rematch(Some(RematchOffer::Guest));
        ui.request_verified_host_rematch();
        assert_eq!(ui.take_rematch_request(), None);
        ui.offer_rematch(Some(RematchOffer::Host { code: code(), summary: "same terms".into() }));
        assert_eq!(ui.take_rematch_request(), None, "publishing the code alone does not start a rematch");
        ui.request_verified_host_rematch();
        assert_eq!(ui.take_rematch_request(), Some(RematchRequest::Host));
        ui.quit.store(true, std::sync::atomic::Ordering::Relaxed);
        ui.request_verified_host_rematch();
        assert_eq!(ui.take_rematch_request(), None);
        let mut controls = RematchControls::default();
        controls.sync(Some(&RematchOffer::Guest), true, 1);
        let code = code();
        let batch = code.chars().map(PromptKey::Character).chain([PromptKey::Enter]);
        let requests: Vec<_> = batch.filter_map(|key| controls.key(key)).collect();
        assert_eq!(requests, vec![RematchRequest::Join(code)]);
    }
    #[test]
    fn compact_codes_and_queue_receipt_remain_complete_on_a_small_terminal() {
        use kaspa_consensus_core::Hash;
        use kaspa_pong::node::queue_codes::{Descriptor, HostCode};
        let key =
            secp256k1::Keypair::from_secret_key(&secp256k1::Secp256k1::new(), &secp256k1::SecretKey::from_slice(&[47; 32]).unwrap());
        let terms = invitations::GameTerms { speed: GameSpeed::Medium, ball_count: 2, win_score: 3, stake_kas: 201 };
        let code = HostCode {
            network: [0; 8],
            tag: invitations::new_rendezvous_tag(terms).unwrap(),
            queue: Descriptor {
                owner: key.x_only_public_key().0.serialize().to_vec(),
                id: Hash::from_bytes([1; 32]),
                last_game: Hash::from_bytes([2; 32]),
                generation: 1,
                reserves: [100_000_000; 3],
                side: 1,
            },
        }
        .text()
        .unwrap();
        assert!(code.len() <= 61);
        let setup = network_ui::wrap_rematch_frame(&format!("HOST\n{}\nCODE: {code}\nWaiting for the guest", terms.summary()), 79);
        let screen = ScreenFrame::compose(&setup, None, None, (80, 25));
        let visible = screen.rows.iter().map(|r| r.text.as_str()).collect::<Vec<_>>().join("\n");
        assert!(visible.split_whitespace().collect::<String>().contains(&code.split_whitespace().collect::<String>()));
        let status = "Settlement accepted. Winnings remain in your reusable queues.";
        let d = display();
        let mut controls = RematchControls::default();
        controls.sync(Some(&RematchOffer::Host { code: code.clone(), summary: terms.summary() }), true, 1);
        let completed = network_ui::completed_frame(&result(), Some(0), "PONG", status, d.spending.as_ref(), "TKAS");
        assert!(!completed.contains("winning player address"));
        let frame = network_ui::wrap_rematch_frame(&network_ui::rematch_frame(&completed, &controls, false), 79);
        let screen = ScreenFrame::compose(
            &frame,
            Some("ACCEPTED ACTION\ntxid"),
            Some("REORG OCCURRED\nbranch changed\nR acknowledges"),
            (80, 25),
        );
        let visible = screen.rows.iter().map(|r| r.text.as_str()).collect::<Vec<_>>().join("\n");
        assert!(visible.split_whitespace().collect::<String>().contains(&code.split_whitespace().collect::<String>()), "{visible}");
        for text in ["Your game network fees paid", "Pending fees", status, "Enter: wait for rematch", "Esc: main menu"] {
            assert!(visible.contains(text), "missing {text}: {visible}");
        }
        let mut guest = RematchControls::default();
        guest.sync(Some(&RematchOffer::Guest), true, 1);
        for c in code.chars() {
            guest.key(PromptKey::Character(c));
        }
        assert_eq!(guest.key(PromptKey::Enter), Some(RematchRequest::Join(code)));
    }

    #[test]
    fn publishing_an_offer_alone_does_not_create_a_request_or_quit() {
        let ui = Frontend::new(false, false, 0, "testnet", std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true))).unwrap();
        ui.offer_rematch(Some(RematchOffer::Guest));
        assert_eq!(ui.take_rematch_request(), None);
        assert!(!ui.quit.load(std::sync::atomic::Ordering::Relaxed));
        ui.offer_rematch(None);
        assert_eq!(ui.take_rematch_request(), None);
    }
}

mod movement_batching {
    use kaspa_consensus_core::Hash;
    use kaspa_pong::{engine::*, network_ui};
    use std::{
        collections::VecDeque,
        time::{Duration, Instant},
    };

    fn hash(n: u8) -> Hash {
        Hash::from_bytes([n; 32])
    }

    fn inputs(directions: &[i64]) -> (network_ui::InputPreview, VecDeque<network_ui::Movement>) {
        let now = Instant::now();
        let mut preview = network_ui::InputPreview::default();
        let queue = directions
            .iter()
            .enumerate()
            .map(|(i, direction)| {
                let movement = network_ui::Movement { direction: *direction, pressed: now + Duration::from_millis(i as u64) };
                preview.push(movement.clone());
                movement
            })
            .collect();
        (preview, queue)
    }

    #[test]
    fn opposite_unsent_inputs_cancel_without_moving_target_including_at_edges() {
        assert_eq!(DEFAULT_BALL_TICK_DAA, 7);
        for center in PADDLE_MIN_Y..=PADDLE_MAX_Y {
            for directions in [&[-1, 1][..], &[1, -1], &[-1, -1, 1, 1], &[1, -1, 1], &[-1, 1, 1, -1]] {
                let (mut preview, mut queue) = inputs(directions);
                let mut world = World::opening(vec![1; 32], vec![2; 32]);
                world.left_y = center;
                let before = preview.paddle(&world, 0, &[], Instant::now()).0;
                let removed = preview.cancel_unsent(&mut queue, &world, 0, &[]);
                assert_eq!(preview.paddle(&world, 0, &[], Instant::now()).0, before);
                assert_eq!(queue.len() + removed, directions.len());
                if center == 16 && directions.len() == 2 {
                    assert_eq!(removed, 2);
                    assert!(queue.is_empty());
                }
            }
        }
    }

    #[test]
    fn nonconsecutive_opposites_cancel_across_issued_commands_and_retries() {
        let world = World::opening(vec![1; 32], vec![2; 32]);
        for retry in [false, true] {
            let (mut preview, mut queue) = inputs(&[-1, 1, 1, -1, -1, 1]);
            let first_issued = queue[1].clone();
            let second_issued = queue[4].clone();
            preview.submitted(first_issued.pressed, hash(81));
            preview.submitted(second_issued.pressed, hash(82));
            if retry {
                preview.requeue(&first_issued);
                preview.requeue(&second_issued);
            } else {
                queue.remove(4);
                queue.remove(1);
            }
            let before = preview.paddle(&world, 0, &[], Instant::now()).0;
            assert_eq!(preview.cancel_unsent(&mut queue, &world, 0, &[]), 4);
            assert_eq!(preview.paddle(&world, 0, &[], Instant::now()), (before, 2));
            assert_eq!(queue.len(), if retry { 2 } else { 0 });
            if retry {
                assert_eq!(queue[0].pressed, first_issued.pressed);
                assert_eq!(queue[1].pressed, second_issued.pressed);
            }
        }
    }

    #[test]
    fn cancellation_leaves_no_neutral_unsent_pair_even_near_edges() {
        for center in [PADDLE_MIN_Y, PADDLE_MIN_Y + 1, 16, PADDLE_MAX_Y - 1, PADDLE_MAX_Y] {
            for pattern in 0..64 {
                let directions = (0..6).map(|i| if pattern & (1 << i) == 0 { -1 } else { 1 }).collect::<Vec<_>>();
                let (mut preview, mut queue) = inputs(&directions);
                let mut world = World::opening(vec![1; 32], vec![2; 32]);
                world.left_y = center;
                let original = preview.paddle(&world, 0, &[], Instant::now()).0;
                preview.cancel_unsent(&mut queue, &world, 0, &[]);
                assert_eq!(preview.paddle(&world, 0, &[], Instant::now()).0, original);
                for i in 0..queue.len() {
                    for j in i + 1..queue.len() {
                        if queue[i].direction == -queue[j].direction {
                            let without = queue
                                .iter()
                                .enumerate()
                                .filter(|(k, _)| *k != i && *k != j)
                                .fold(center, |y, (_, movement)| (y + movement.direction).clamp(PADDLE_MIN_Y, PADDLE_MAX_Y));
                            assert_ne!(without, original, "a cancellable pair was left behind");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn issued_inputs_and_their_retries_are_never_cancelled() {
        let world = World::opening(vec![1; 32], vec![2; 32]);
        let (mut preview, mut queue) = inputs(&[-1, 1]);
        let issued = queue.pop_front().unwrap();
        preview.submitted(issued.pressed, hash(80));
        assert_eq!(preview.cancel_unsent(&mut queue, &world, 0, &[]), 0);
        assert_eq!(queue.len(), 1);
        assert_eq!(preview.paddle(&world, 0, &[], Instant::now()), (16, 2));
        preview.requeue(&issued);
        queue.push_front(issued);
        assert_eq!(preview.cancel_unsent(&mut queue, &world, 0, &[]), 0, "previously issued retries remain protected");
        assert_eq!(queue.len(), 2);
    }

    fn queued(directions: &[i64], interval_ms: u64) -> (network_ui::InputPreview, VecDeque<network_ui::Movement>) {
        let mut preview = network_ui::InputPreview::default();
        let now = Instant::now();
        let queue = directions
            .iter()
            .enumerate()
            .map(|(i, direction)| {
                let movement =
                    network_ui::Movement { direction: *direction, pressed: now + Duration::from_millis(i as u64 * interval_ms) };
                preview.push(movement.clone());
                movement
            })
            .collect();
        (preview, queue)
    }

    #[test]
    fn rapid_presses_batch_without_waiting_and_respect_burst_direction_and_limit() {
        for (directions, interval, expected) in [
            (&[1, 1, 1, 1, 1][..], 20, 5),
            (&[-1, -1, 1][..], 20, 2),
            (&[1, 1][..], network_ui::MOVEMENT_BATCH_WINDOW.as_millis() as u64 + 1, 2),
            (&[1][..], 0, 1),
        ] {
            let (preview, queue) = queued(directions, interval);
            assert_eq!(preview.movement_batch(&queue).len(), expected);
        }
        let (preview, queue) = queued(&[1; 30], 1);
        assert_eq!(preview.movement_batch(&queue).len(), 27);
    }

    #[test]
    fn batch_acceptance_reconciles_every_press_and_retry_preserves_original_group() {
        let (mut preview, queue) = queued(&[-1; 5], 20);
        let batch = preview.movement_batch(&queue);
        let mut delivery = network_ui::MovementDelivery::default();
        for movement in &batch {
            preview.submitted(movement.pressed, hash(84));
            delivery.submitted(movement.clone(), hash(84));
        }
        let retry = delivery.reconcile(&[], &[]);
        let mut retry_queue = VecDeque::new();
        for movement in retry {
            preview.requeue(&movement);
            retry_queue.push_back(movement);
        }
        assert_eq!(preview.movement_batch(&retry_queue).len(), 5);
        let later = network_ui::Movement { direction: -1, pressed: queue.back().unwrap().pressed + Duration::from_millis(1) };
        preview.push(later.clone());
        retry_queue.push_back(later);
        assert_eq!(preview.movement_batch(&retry_queue).len(), 5, "new inputs cannot join a previously issued batch");
        let mut world = World::opening(vec![1; 32], vec![2; 32]);
        world.left_y = 11;
        for movement in &batch {
            preview.submitted(movement.pressed, hash(85));
        }
        assert_eq!(preview.paddle(&world, 0, &[hash(85)], Instant::now()), (10, 1));
    }
}
