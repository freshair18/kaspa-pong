use super::{Config, Result, Service, Wallet, menu, node};
use kaspa_consensus_core::tx::{Transaction, TransactionOutpoint};
use kaspa_pong::{
    engine::{pubkey, transaction_mass},
    terminal::{PromptKey, Terminal},
};
use node::{
    matchmaking::{Activation, Arena, ArenaWatch, LiveOffer, PublicOffer, READY_WINDOW_DAA, RELEASE_FEE, Ready, Receipt, Refundable},
    rpc::startup::Connection,
};
use secp256k1::Keypair;
use std::{
    fmt::Write,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, watch};

const MARKER: u64 = 100_000_000;
const ARENA_FOOTER: &str = "↑/↓ Select · Enter Open · 1–4 Shortcuts · Esc Back";
const ACTIONS: [&str; 3] = ["Create public invitation", "Create private game", "Join private game by code"];
const TITLE: &str = "PONG ARENA";
type Snapshot = (Arc<Arena>, u64);

#[derive(Default)]
struct Update {
    snapshot: Option<Snapshot>,
    observed_at: Option<Instant>,
    status: String,
}

struct RefreshTask(tokio::task::JoinHandle<()>);

impl Drop for RefreshTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
enum Selection {
    #[default]
    Publish,
    Host,
    Join,
    Offer(TransactionOutpoint),
    Matches,
}

impl Selection {
    fn index(self, ids: &[TransactionOutpoint]) -> usize {
        match self {
            Self::Publish => 0,
            Self::Host => 1,
            Self::Join => 2,
            Self::Offer(out) => ACTIONS.len() + ids.iter().position(|id| *id == out).unwrap_or(ids.len()),
            Self::Matches => ACTIONS.len() + ids.len(),
        }
    }
    fn follow(&mut self, ids: &[TransactionOutpoint]) {
        // Never put another player's wager under Enter after an expiry.
        if let Self::Offer(out) = self
            && !ids.contains(out)
        {
            *self = Self::Matches;
        }
    }
    fn move_by(&mut self, ids: &[TransactionOutpoint], delta: isize) {
        let bottom = ACTIONS.len() + ids.len();
        let row = match (self.index(ids), delta) {
            (0, -1) => bottom,
            (i, 1) if i == bottom => 0,
            (i, _) => i.saturating_add_signed(delta).min(bottom),
        };
        *self = match row {
            0 => Self::Publish,
            1 => Self::Host,
            2 => Self::Join,
            _ if row == bottom => Self::Matches,
            _ => Self::Offer(ids[row - ACTIONS.len()]),
        };
    }
}

async fn catch_up(mut config: Config, recent: mpsc::Sender<ArenaWatch>) -> std::result::Result<ArenaWatch, String> {
    // History uses its own RPC connection so the long replay cannot occupy
    // the connection being used to prepare and submit offers.
    config.broadcast.nodes = 1;
    let mut connection: Connection = Connection::default();
    let node = connection.get(&config).await.map_err(|error| error.to_string())?;
    let scan = ArenaWatch::open_with_recent(&node, |watch| {
        let _ = recent.try_send(watch.clone());
    });
    let history = match tokio::time::timeout(Duration::from_secs(150), scan).await {
        Ok(result) => result.map_err(|error| error.to_string()),
        Err(_) => Err("history scan timed out".into()),
    };
    connection.close().await;
    history
}

async fn refresh(mut connection: Connection, config: Config, mut requested: mpsc::Receiver<()>, updates: watch::Sender<Update>) {
    let (recent_sender, mut recent_updates) = mpsc::channel(2);
    let mut history = Some(Box::pin(catch_up(config.clone(), recent_sender.clone())));
    let mut recent_loaded = false;
    let mut history_error = None;
    let mut retry_history_at = tokio::time::Instant::now();
    let mut complete = false;
    let mut chain = None;
    let mut snapshot = None;
    let mut ticks = tokio::time::interval(Duration::from_secs(2));
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            result = async { history.as_mut().expect("running history scan").await }, if history.is_some() => {
                history = None;
                match result {
                    Ok(watch) => {
                        chain = Some(watch);
                        complete = true;
                        while recent_updates.try_recv().is_ok() {}
                        history_error = None;
                    }
                    Err(error) => {
                        retry_history_at = tokio::time::Instant::now() + Duration::from_secs(5);
                        history_error = Some(error);
                    }
                }
            }
            recent = recent_updates.recv(), if !complete => {
                if let Some(watch) = recent {
                    chain = Some(watch);
                    recent_loaded = true;
                }
            }
            request = requested.recv() => {
                if request.is_none() {
                    return;
                }
                if !complete && history.is_none() {
                    history = Some(Box::pin(catch_up(config.clone(), recent_sender.clone())));
                    history_error = None;
                }
            }
            _ = ticks.tick() => {
                if !complete && history.is_none() && tokio::time::Instant::now() >= retry_history_at {
                    history = Some(Box::pin(catch_up(config.clone(), recent_sender.clone())));
                }
            },
        };
        let result = async {
            let node = connection.get(&config).await.map_err(|error| error.to_string())?;
            if let Some(watch) = chain.as_mut() {
                tokio::time::timeout(Duration::from_secs(35), ArenaWatch::update(watch, &node))
                    .await
                    .map_err(|_| "live update timed out".to_string())?
                    .map_err(|error| error.to_string())?;
            } else {
                chain = Some(ArenaWatch::follow_tip(&node).await.map_err(|error| error.to_string())?);
            }
            let (arena, daa) = chain.as_ref().expect("live feed opened").view();
            Ok::<_, String>((Arc::new(arena), daa))
        }
        .await;
        let observed_at = result.is_ok().then(Instant::now);
        let status = match result {
            Ok(next) => {
                snapshot = Some(next);
                if complete {
                    "Following accepted offers".into()
                } else if let Some(error) = &history_error {
                    format!("Following new offers · earlier offers unavailable: {error}")
                } else if recent_loaded {
                    "Newest offers first. Checking earlier offers.".into()
                } else {
                    "Checking newest offers…".into()
                }
            }
            Err(error) => {
                if error.starts_with("the arena cursor was reorganized") {
                    chain = None;
                    snapshot = None;
                    complete = false;
                    recent_loaded = false;
                    if history.is_none() {
                        history = Some(Box::pin(catch_up(config.clone(), recent_sender.clone())));
                        history_error = None;
                    }
                }
                format!("Refresh stalled · {error}")
            }
        };
        if updates.send(Update { snapshot: snapshot.clone(), observed_at, status }).is_err() {
            return;
        }
    }
}

#[derive(Default)]
enum Feedback {
    #[default]
    None,
    Status(String),
    Warning(String),
}

impl Feedback {
    fn text(&self) -> &str {
        match self {
            Self::None => "",
            Self::Status(text) | Self::Warning(text) => text,
        }
    }

    fn panels<'a>(&self, controls: &str, text: &'a str) -> (String, Option<&'a str>) {
        match self {
            Self::Warning(_) if !text.is_empty() => (controls.into(), Some(text)),
            Self::Status(_) if !text.is_empty() => (format!("{controls}\n{text}"), None),
            _ => (controls.into(), None),
        }
    }
}

enum MatchAction {
    Open(TransactionOutpoint),
    Return(String),
    Prepare { wager: u64, guest: bool, outpoint: TransactionOutpoint },
    Launch(Box<(Activation, Option<Transaction>)>),
}

pub async fn open(c: &Config, wallet: &Wallet, connection: &mut Connection, settings: &mut menu::GameSettings) -> Result<()> {
    let player = &wallet.player;
    // Keep private play reachable when a terminal is redirected.
    if !super::interactive(false) {
        return match menu::queue_choice(TITLE, "  2  Create private game\n  3  Join private game by code", "23")? {
            Some('2') => super::host(c, Some(wallet), false, connection, settings, Instant::now()).await,
            Some('3') => match menu::interactive_code()? {
                menu::Prompt::Selected(code) => {
                    super::join(c, Some(wallet), &code, false, connection, Instant::now(), &mut settings.big_scores).await
                }
                _ => Ok(()),
            },
            _ => Ok(()),
        };
    }
    let mut terminal = Terminal::new()?;
    terminal.begin_prompt()?;
    let (request, requested) = mpsc::channel(1);
    let status = format!("Checking newest offers on {}…", c.network);
    let (updates, state) = watch::channel(Update { observed_at: None, snapshot: None, status });
    let _task = RefreshTask(tokio::spawn(refresh(connection.clone(), c.clone(), requested, updates)));
    let mut selection = Selection::default();
    let mut feedback = Feedback::default();
    let mut notified_claims = std::collections::HashSet::new();
    loop {
        let (status, snapshot) = {
            let update = state.borrow();
            (update.status.clone(), update.snapshot.clone())
        };
        if let Some((arena, daa)) = &snapshot {
            let previous = notified_claims.len();
            notified_claims.extend(
                arena
                    .claims()
                    .filter(|claim| claim.host() == player.x_only_public_key().0 && *daa < claim.expiry_daa())
                    .map(|claim| claim.outpoint()),
            );
            if notified_claims.len() > previous {
                feedback = Feedback::Status("A guest accepted your offer. Open My matches below.".into());
            }
        }
        let (width, height) = crossterm::terminal::size().unwrap_or((80, 24));
        let width = usize::from(width.saturating_sub(1)).max(1);
        let clean_feedback = feedback.text().replace('\n', " ");
        let notice = super::network_ui::wrap_rematch_frame(&clean_feedback, width).lines().take(2).collect::<Vec<_>>().join("\n");
        let (activity, warning) = feedback.panels(ARENA_FOOTER, &notice);
        let body_height =
            usize::from(height).saturating_sub(activity.lines().count() + warning.map_or(0, |text| text.lines().count()));
        let mut offers = snapshot.as_ref().map_or_else(Vec::new, |(arena, daa)| arena.offers(*daa).collect::<Vec<_>>());
        offers.sort_by_key(|offer| {
            let cell = offer.cell();
            (std::cmp::Reverse(cell.utxo.block_daa_score), cell.outpoint.transaction_id)
        });
        let ids = offers.iter().map(|offer| offer.cell().outpoint).collect::<Vec<_>>();
        selection.follow(&ids);

        let live_daa = snapshot.as_ref().map_or(0, |(_, d)| *d);
        let frame = arena_frame(&status, &offers, selection.index(&ids), body_height, player.x_only_public_key().0, width, live_daa)?;
        terminal.draw_with_panels(&frame, Some(&activity), warning)?;
        match terminal.arena_key(Duration::from_millis(100))? {
            Some(PromptKey::Back | PromptKey::Exit) => return Ok(()),
            Some(PromptKey::Previous) => {
                selection.move_by(&ids, -1);
                continue;
            }
            Some(PromptKey::Next) => {
                selection.move_by(&ids, 1);
                continue;
            }
            Some(PromptKey::Character(direction @ ('[' | ']'))) => {
                let step = offer_page(body_height, width) as isize;
                selection.move_by(&ids, if direction == '[' { -step } else { step });
                continue;
            }
            Some(PromptKey::Character(ch @ '1'..='4')) => {
                selection = [Selection::Publish, Selection::Host, Selection::Join, Selection::Matches][usize::from(ch as u8 - b'1')];
            }
            Some(PromptKey::Enter) => {}
            _ => continue,
        }
        let mut focus = match selection {
            Selection::Publish => {
                drop(terminal);
                let prepared = async {
                    let service = super::service(c, Some(wallet), connection)?;
                    let wager = u64::from(settings.stake_kas) * 100_000_000;
                    super::choose_set(&service, wager, super::interactive(false)).await
                }
                .await;
                terminal = Terminal::new()?;
                terminal.begin_prompt()?;
                match prepared {
                    Ok(Some(_)) => {}
                    Ok(None) => {
                        feedback = Feedback::Status("Queue setup cancelled. No invitation was posted.".into());
                        continue;
                    }
                    Err(error) => {
                        feedback = Feedback::Warning(error.to_string());
                        continue;
                    }
                }
                let posted = post(c, player, connection, *settings, &terminal).await;
                let _ = request.try_send(());
                terminal.begin_prompt()?;
                match posted {
                    Ok(Some(outpoint)) => Some(outpoint),
                    Ok(None) => {
                        feedback = Feedback::None;
                        continue;
                    }
                    Err(error) => {
                        feedback = Feedback::Warning(error.to_string());
                        continue;
                    }
                }
            }
            Selection::Host => {
                drop(terminal);
                return super::host(c, Some(wallet), false, connection, settings, Instant::now()).await;
            }
            Selection::Offer(outpoint) => {
                let Some(offer) = offers.iter().find(|o| o.cell().outpoint == outpoint) else {
                    feedback = Feedback::Status("Select an open offer to accept.".into());
                    continue;
                };
                if offer.cell().state.host() == player.x_only_public_key().0 {
                    Some(offer.cell().outpoint)
                } else {
                    let accepted = claim_offer(c, player, connection, offer, &terminal).await;
                    let _ = request.try_send(());
                    terminal.begin_prompt()?;
                    match accepted {
                        Ok(Some(outpoint)) => Some(outpoint),
                        Ok(None) => {
                            feedback = Feedback::None;
                            continue;
                        }
                        Err(error) => {
                            feedback = Feedback::Warning(error.to_string());
                            continue;
                        }
                    }
                }
            }
            Selection::Join => {
                drop(terminal);
                match menu::interactive_code()? {
                    menu::Prompt::Selected(code) => {
                        return super::join(c, Some(wallet), &code, false, connection, Instant::now(), &mut settings.big_scores).await;
                    }
                    menu::Prompt::Back => {
                        terminal = Terminal::new()?;
                        terminal.begin_prompt()?;
                        continue;
                    }
                    menu::Prompt::Exit => return Ok(()),
                }
            }
            Selection::Matches => None,
        };

        let service = match super::service(c, Some(wallet), connection) {
            Ok(service) => service,
            Err(error) => {
                feedback = Feedback::Warning(error.to_string());
                continue;
            }
        };
        loop {
            feedback = match my_matches(c, player, connection, &terminal, &state, &service, focus).await {
                Ok(MatchAction::Return(message)) => Feedback::Status(message),
                Ok(MatchAction::Open(outpoint)) => {
                    focus = Some(outpoint);
                    continue;
                }
                Ok(MatchAction::Prepare { wager, guest, outpoint }) => {
                    drop(terminal);
                    let result = super::create_set(&service, wager, super::interactive(false), guest).await;
                    terminal = Terminal::new()?;
                    match result {
                        Ok(Some(_)) => {
                            focus = Some(outpoint);
                            continue;
                        }
                        Ok(None) => Feedback::Status("Queue setup cancelled.".into()),
                        Err(error) => Feedback::Warning(error.to_string()),
                    }
                }
                Ok(MatchAction::Launch(launch)) => {
                    let (activation, release) = *launch;
                    drop(terminal);
                    match super::launch_public(service, activation, release, connection, settings).await {
                        Ok(()) => return Ok(()),
                        Err(error) => {
                            terminal = Terminal::new()?;
                            Feedback::Warning(error.to_string())
                        }
                    }
                }
                Err(error) => Feedback::Warning(error.to_string()),
            };
            let _ = request.try_send(());
            terminal.begin_prompt()?;
            break;
        }
    }
}

fn remaining(expiry: u64, daa: u64) -> String {
    let seconds = expiry.saturating_sub(daa).div_ceil(10);
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

fn offer_page(height: usize, width: usize) -> usize {
    // Leave room for the header, three actions, status, list title, and My matches.
    let fixed = if height >= 18 { 12 } else { 8 };
    let details = 4 + 68_usize.div_ceil(width);
    let free = height.saturating_sub(fixed);
    if free >= details + 3 { free - details } else { free.max(1) }
}

fn arena_frame(
    status: &str,
    offers: &[&LiveOffer],
    selected: usize,
    height: usize,
    player: secp256k1::XOnlyPublicKey,
    width: usize,
    daa: u64,
) -> Result<String> {
    let mut frame = format!("{TITLE}\n");
    let spacious = height >= 18;
    for (row, label) in ACTIONS.iter().enumerate() {
        if spacious {
            frame.push('\n');
        }
        let marker = if selected == row { "›" } else { " " };
        let _ = writeln!(frame, "{marker} {}  {label}", row + 1);
    }
    if spacious {
        frame.push('\n');
    }
    let index = selected.checked_sub(ACTIONS.len()).filter(|&n| n < offers.len());
    let page = offer_page(height, width);
    let start = (index.unwrap_or(0) / page) * page;
    if height >= 8 {
        let _ = writeln!(frame, "{status}");
    }
    if offers.is_empty() {
        let _ = writeln!(
            frame,
            "{}",
            if status == "Following accepted offers" { "No open offers found." } else { "Waiting for public invitations…" }
        );
    } else if !offers.is_empty() && height >= 8 {
        let _ = writeln!(frame, "PUBLIC INVITATIONS   {}–{} of {}", start + 1, (start + page).min(offers.len()), offers.len());
    }
    for (row, offer) in offers.iter().enumerate().skip(start).take(page) {
        let offer = &offer.cell().state;
        let terms = offer.terms()?;
        let pointer = if Some(row) == index { "›" } else { " " };
        let kind = if offer.is_standard()? { "" } else { " · Custom" };
        let balls = if terms.ball_count == 1 { "ball" } else { "balls" };
        let yours = if offer.host() == player { " · Yours" } else { "" };

        let _ = writeln!(
            frame,
            "{pointer} {}  {} · {} {balls} · {} KAS each{kind}{yours}",
            remaining(offer.expiry_daa(), daa),
            terms.speed.label(),
            terms.ball_count,
            terms.stake_kas
        );
    }
    if frame.lines().count() + 5 + 68_usize.div_ceil(width) <= height
        && let Some(offer) = index.and_then(|i| offers.get(i))
    {
        let offer = &offer.cell().state;
        let terms = offer.terms()?;
        let _ = writeln!(
            frame,
            "\nMATCH DETAILS\nFirst to {} · {} DAA per ball step\nOffer expires at DAA {}",
            terms.win_score,
            terms.speed.tick_daa(),
            offer.expiry_daa()
        );
        let code = format!("CODE: {}", offer.game_code()?);
        for part in code.as_bytes().chunks(width) {
            let _ = writeln!(frame, "{}", std::str::from_utf8(part)?);
        }
    }
    let marker = if selected == ACTIONS.len() + offers.len() { "›" } else { " " };
    let mut rows = frame.lines().take(height.saturating_sub(1)).collect::<Vec<_>>();
    rows.resize(height.saturating_sub(1), "");
    Ok(format!("{}\n{marker} 4  My matches", rows.join("\n")))
}

async fn post(
    c: &Config,
    player: &Keypair,
    connection: &mut Connection,
    settings: menu::GameSettings,
    terminal: &Terminal,
) -> Result<Option<TransactionOutpoint>> {
    terminal.draw_with_panels(TITLE, Some("Preparing new match…\nEsc: back"), None)?;
    let lifetime = u64::from(settings.invitation_seconds) * 10;
    let prepare = async {
        let node = connection.get(c).await?;
        let daa = node.info().await?.virtual_daa_score;
        let offer = PublicOffer::create(&c.network, player, settings.terms(), daa, lifetime)?;
        let reserved = node::reservations::reserved()?;
        let coins = node.funding_candidates(&pubkey(player), 1, c.coinbase_maturity_daa, &reserved).await?;
        if coins.iter().fold(0_u64, |balance, coin| balance.saturating_add(coin.utxo.amount)) <= MARKER {
            return Err("Posting needs 1 KAS for the refundable output, plus a network fee.".into());
        }
        let (_preview, _, used, fee) =
            node::queue_sets::funded_transaction(c, &coins, |coins, fee| Ok((offer.publish(player, MARKER, coins, fee)?, ())))?;
        let inputs = node::reservations::Claim::inputs(used.iter().map(|coin| coin.outpoint).collect())?;
        Ok::<_, Box<dyn std::error::Error>>((node, offer, used, inputs, fee))
    };
    let cancel = async {
        loop {
            if matches!(terminal.arena_key(Duration::ZERO)?, Some(PromptKey::Back | PromptKey::Exit)) {
                return Ok::<_, std::io::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    };
    let (node, offer, used, inputs, fee) = tokio::select! {
        biased;
        cancelled = cancel => {
            cancelled?;
            return Ok(None);
        }
        prepared = prepare => prepared?,
    };
    let terms = offer.terms()?.summary();
    let body = format!(
        "{terms}\n\nRefundable offer output: {} KAS\nNetwork fee: {} KAS\nYour wager stays in your wallet.\nStay on the match screen to start when a guest arrives.\nPong sends Ready and launch transactions automatically within your {} KAS fee limit per transaction.\nOpen for about {} seconds after approval ({lifetime} DAA).",
        menu::format_kas(MARKER),
        menu::format_kas(fee),
        menu::format_kas(c.fee_sompi),
        settings.invitation_seconds,
    );
    if !menu::operation_review_on(terminal, "POST PUBLIC OFFER", &body, None)? {
        return Ok(None);
    }
    // Reviewing the wager and fee must not consume the invitation window.
    // Keep exactly the approved terms, marker, source coins and fee.
    let offer = PublicOffer::create(&c.network, player, offer.terms()?, node.info().await?.virtual_daa_score, lifetime)?;
    let tx = offer.publish(player, MARKER, &used, fee)?;
    let receipt = Receipt::publication(tx, &offer);
    receipt.save(Path::new("."), player)?;
    let result = connection.submit(&node, receipt.transaction()).await;
    drop(inputs);
    result?;
    Ok(Some(receipt.outpoint()))
}

async fn claim_offer(
    c: &Config,
    player: &Keypair,
    connection: &mut Connection,
    offer: &LiveOffer,
    terminal: &Terminal,
) -> Result<Option<TransactionOutpoint>> {
    terminal.draw_with_panels(TITLE, Some("Checking the offer is still open…"), None)?;
    let node = connection.get(c).await?;
    let cell = offer.cell();
    let daa = node.info().await?.virtual_daa_score;
    let live = node.utxos(std::slice::from_ref(&cell.utxo.script_public_key)).await?;
    if !live.iter().any(|coin| coin.outpoint == cell.outpoint && coin.utxo == cell.utxo) {
        return Err("This offer has already been spent or reorganized. Refresh the arena.".into());
    }
    let reserved = node::reservations::reserved()?;
    let coins = node.funding_candidates(&pubkey(player), 1, c.coinbase_maturity_daa, &reserved).await?;
    let (tx, _, used, fee) =
        node::queue_sets::funded_transaction(c, &coins, |coins, fee| Ok((offer.claim(player, daa, coins, fee)?, ())))?;
    let inputs =
        node::reservations::Claim::inputs(std::iter::once(cell.outpoint).chain(used.iter().map(|coin| coin.outpoint)).collect())?;
    let terms = cell.state.terms()?;
    let body = format!(
        "{}

Accepting reserves your {} KAS wager. Acceptance fee: {} KAS.
Stay here after approval to join when the host is ready.
Automatic network fees are capped at {} KAS per transaction.
The release costs {} KAS from the held wager.
If the match does not launch, recover your wager after expiry (about {} left).",
        terms.summary(),
        terms.stake_kas,
        menu::format_kas(fee),
        menu::format_kas(c.fee_sompi),
        menu::format_kas(RELEASE_FEE),
        remaining(cell.state.expiry_daa(), daa),
    );
    if !menu::operation_review_on(terminal, "ACCEPT PUBLIC MATCH", &body, None)? {
        return Ok(None);
    }
    if node.info().await?.virtual_daa_score >= cell.state.expiry_daa() {
        return Err("This offer expired during approval.".into());
    }
    let receipt = Receipt::claim(tx, &cell.state, player.x_only_public_key().0);
    receipt.save(Path::new("."), player)?;
    let result = connection.submit(&node, receipt.transaction()).await;
    drop(inputs);
    result?;
    Ok(Some(receipt.outpoint()))
}

#[derive(Clone, Copy)]
struct ReadyIntent {
    claim: TransactionOutpoint,
    issued: u64,
    fee: u64,
}

impl ReadyIntent {
    fn active_for(self, claim: TransactionOutpoint, daa: u64) -> bool {
        self.claim == claim && daa.checked_sub(self.issued).is_some_and(|age| age < READY_WINDOW_DAA)
    }
}

async fn signal_ready(
    c: &Config,
    player: &Keypair,
    connection: &mut Connection,
    claim: &node::matchmaking::AcceptedClaim,
    terminal: &Terminal,
) -> Result<ReadyIntent> {
    terminal.draw_with_panels("PUBLIC MATCH", Some("Sending Ready…"), None)?;
    let node = connection.get(c).await?;
    if !claim.is_live(&node).await? {
        return Err("The wager is no longer held. Check My matches for its status.".into());
    }
    let reserved = node::reservations::reserved()?;
    let coins = node.funding_candidates(&pubkey(player), 1, c.coinbase_maturity_daa, &reserved).await?;
    let daa = node.info().await?.virtual_daa_score;
    let ready = Ready::sign(claim, claim.readiness_round(), player, daa)?;
    let (tx, _, used, fee) =
        node::queue_sets::funded_transaction(c, &coins, |coins, fee| Ok((ready.publish(player, coins, fee)?, ())))?;
    let _inputs = node::reservations::Claim::inputs(used.iter().map(|coin| coin.outpoint).collect())?;
    connection.submit(&node, &tx).await?;
    Ok(ReadyIntent { claim: claim.outpoint(), issued: ready.issued(), fee })
}

/// A selected receipt can be checked independently of the full Arena scan.
async fn follow_receipt(
    c: Config,
    player: Keypair,
    mut connection: Connection,
    receipt: Receipt,
    updates: watch::Sender<(u64, Option<Refundable>)>,
) {
    loop {
        let check = async {
            let node = connection.get(&c).await?;
            let daa = node.info().await?.virtual_daa_score;
            let output = receipt.recover(&node, &player).await?;
            Ok::<_, Box<dyn std::error::Error>>((daa, output))
        };
        if let Ok(Ok(value)) = tokio::time::timeout(Duration::from_secs(6), check).await
            && updates.send(value).is_err()
        {
            return;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

async fn my_matches(
    c: &Config,
    player: &Keypair,
    connection: &mut Connection,
    terminal: &Terminal,
    updates: &watch::Receiver<Update>,
    service: &Service,
    focus: Option<TransactionOutpoint>,
) -> Result<MatchAction> {
    let mut receipts = Receipt::load(&c.network, Path::new("."), player)?;
    receipts.retain(|receipt| focus.is_none_or(|outpoint| receipt.outpoint() == outpoint));
    if receipts.is_empty() {
        return Ok(MatchAction::Return("No saved offers or claims for this wallet.".into()));
    }
    let node = if focus.is_none() {
        terminal.draw_with_panels("MY MATCHES", Some("Checking saved offers and claims…"), None)?;
        Some(connection.get(c).await?)
    } else {
        None
    };
    let daa = match &node {
        Some(node) => node.info().await?.virtual_daa_score,
        None => 0,
    };
    let mut matches = Vec::new();
    for receipt in receipts {
        let offer = receipt.offer()?;
        let output = match &node {
            Some(node) => receipt.recover(node, player).await?,
            None => None,
        };
        let recovery = receipt.submitted_recovery(Path::new("."), player)?;
        matches.push((receipt, offer, output, recovery));
    }
    matches.sort_by_key(|(_, offer, _, _)| std::cmp::Reverse(offer.expiry_daa()));
    let (receipt_updates, receipt_status) = watch::channel((0, None));
    let _follow_receipt = focus.map(|_| {
        let task = follow_receipt(c.clone(), *player, connection.clone(), matches[0].0.clone(), receipt_updates);
        RefreshTask(tokio::spawn(task))
    });
    terminal.begin_prompt()?;
    let mut index = 0usize;
    let mut notice = Feedback::default();
    let mut local_ready: Option<ReadyIntent> = None;
    let mut ready_attempts = 0;
    let mut ready_failed = false;
    loop {
        let (receipt, offer, saved_output, recovery) = &matches[index];
        let live_receipt = receipt_status.borrow().clone();
        let output = if focus.is_some() { &live_receipt.1 } else { saved_output };
        let (snapshot, chain_fresh) = {
            let update = updates.borrow();
            (update.snapshot.clone(), update.observed_at.is_some_and(|at| at.elapsed() < Duration::from_secs(5)))
        };
        let arena = snapshot.as_ref().map(|(arena, _)| arena.as_ref());
        let live_daa = snapshot.as_ref().map_or(daa, |(_, score)| *score).max(live_receipt.0);
        let replayed_claim = arena.and_then(|arena| {
            arena.claims().find(|claim| {
                if receipt.is_guest() { claim.outpoint() == receipt.outpoint() } else { claim.offer_outpoint() == receipt.outpoint() }
            })
        });
        let receipt_claim = match output {
            Some(Refundable::Guest(claim)) => Some(claim),
            _ => None,
        };
        let current_claim = replayed_claim.or(receipt_claim);
        let activation = arena.and_then(|arena| {
            arena.activations().find(|activation| {
                if receipt.is_guest() {
                    activation.claim.outpoint() == receipt.outpoint()
                } else {
                    activation.claim.offer_outpoint() == receipt.outpoint()
                }
            })
        });
        let launchable = activation.filter(|activation| chain_fresh && live_daa < activation.deadline);
        let pair_ready =
            chain_fresh && current_claim.is_some_and(|claim| arena.is_some_and(|arena| arena.both_ready(claim, live_daa)));
        let queues_ready = !Service::available(&service.snapshot()).is_empty();
        let locally_ready = |outpoint| local_ready.is_some_and(|ready| ready.active_for(outpoint, live_daa));
        let peer_ready = current_claim.is_some_and(|claim| {
            let peer = if receipt.is_guest() { claim.host() } else { claim.guest() };
            chain_fresh && arena.is_some_and(|arena| arena.ready_for(claim, peer, live_daa))
        });
        let ready_to_signal = current_claim.filter(|claim| live_daa < claim.expiry_daa());
        let send_ready = focus.is_some()
            && queues_ready
            && !ready_failed
            && ready_to_signal.is_some_and(|claim| !locally_ready(claim.outpoint()))
            && (ready_attempts == 0 || (ready_attempts == 1 && peer_ready));
        let auto_launch = focus.is_some()
            && (launchable.is_some()
                || (pair_ready && !receipt.is_guest() && current_claim.is_some_and(|claim| locally_ready(claim.outpoint()))));
        let accepted_spend = arena.and_then(|arena| arena.spend_of(receipt.outpoint()));
        let lost_seat = receipt.is_guest()
            && receipt
                .transaction()
                .inputs
                .first()
                .and_then(|input| arena?.spend_of(input.previous_outpoint))
                .is_some_and(|spend| spend != receipt.transaction().id());
        let expiry = current_claim.map(|claim| claim.expiry_daa());
        let recovery_id = recovery.as_ref().map(|tx| tx.id());
        let status = match output {
            _ if launchable.is_some() => "Both ready · wager released for launch".into(),
            _ if activation.is_some() => "Launch window closed · wager released for match entry".into(),
            _ if accepted_spend.is_some() && accepted_spend == recovery_id => {
                format!("Recovery confirmed · {}", recovery_id.unwrap())
            }
            _ if current_claim.is_some() && !receipt.is_guest() => "GUEST JOINED. Your offer deposit was returned.".into(),
            _ if accepted_spend.is_some() => format!("Output spent · {}", accepted_spend.unwrap()),
            _ if lost_seat => "This offer was taken before your acceptance confirmed.".into(),
            _ if receipt.is_guest() && expiry.is_some_and(|expiry| expiry > live_daa) => {
                format!("Accepted · wager refundable at DAA {}", expiry.unwrap())
            }
            _ if receipt.is_guest() && expiry.is_some() => "Refund available".into(),
            Some(output) if receipt.is_guest() => match output.expiry() {
                Some(expiry) if expiry > live_daa => format!("Claimed · wager refundable at DAA {expiry}"),
                _ => "Refund available".into(),
            },
            Some(_) if focus.is_some() && offer.expiry_daa() > live_daa => {
                format!("{} remaining · Waiting for a guest", remaining(offer.expiry_daa(), live_daa))
            }
            Some(_) if offer.expiry_daa() > live_daa => {
                format!("{} remaining · Withdraw available", remaining(offer.expiry_daa(), live_daa))
            }
            Some(_) => "Expired · offer output can be withdrawn".into(),
            None if recovery_id.is_some() => format!("Saved recovery transaction · {}", recovery_id.unwrap()),
            None if focus.is_some() && !receipt.is_guest() && live_daa < offer.expiry_daa() => {
                "Offer submitted. Waiting for a guest to accept.".into()
            }
            None if focus.is_some() && receipt.is_guest() => "Waiting for the network to confirm your acceptance…".into(),
            None => "No confirmed unspent output · pending or already spent".into(),
        };
        let action = if receipt.is_guest() && expiry.is_some_and(|expiry| expiry <= live_daa) {
            Some("Refund wager")
        } else {
            output.as_ref().and_then(|output| {
                (accepted_spend.is_none() && output.expiry().is_none_or(|expiry| expiry <= live_daa)).then_some(output.label())
            })
        };
        let readiness = if ready_to_signal.is_some() && focus.is_some() {
            let text = if auto_launch {
                "Both players ready. Opening the court."
            } else if !queues_ready {
                "Prepare reusable queues to play."
            } else if send_ready {
                "Getting ready automatically."
            } else if ready_failed {
                "Ready failed. Reopen this match to retry."
            } else if !chain_fresh {
                "Waiting for the live chain."
            } else if pair_ready && receipt.is_guest() {
                "Both players ready. Waiting for the host to open the court."
            } else if ready_to_signal.is_some_and(|claim| locally_ready(claim.outpoint())) {
                "Ready sent. Stay here while your opponent gets ready."
            } else if ready_attempts >= 2 {
                "Ready expired. Reopen this match to try again."
            } else {
                "Waiting for your opponent to return."
            };
            format!("\n{text}")
        } else {
            String::new()
        };
        let role = if receipt.is_guest() { "Guest" } else { "Host" };
        let can_open = focus.is_none()
            && (launchable.is_some()
                || ready_to_signal.is_some()
                || (!receipt.is_guest() && accepted_spend.is_none() && live_daa < offer.expiry_daa()));
        let action_label = if can_open {
            "Enter: open match\n".into()
        } else if focus.is_some() && ready_to_signal.is_some() && !queues_ready {
            "Enter: prepare reusable queues\n".into()
        } else if auto_launch {
            "Stay on this screen to join automatically.\n".into()
        } else {
            action.map_or_else(String::new, |label| format!("Enter: {label}\n"))
        };
        let (heading, navigation) = if focus.is_some() {
            (format!("PUBLIC MATCH\n\n{role}"), "Esc: back to Arena")
        } else {
            (format!("MY MATCHES\n\n{} of {} · {role}", index + 1, matches.len()), "↑/↓: browse · Esc: back")
        };
        let frame = format!(
            "{heading}\n{}\n{status}{readiness}\n\nTransaction\n{}\n\n{action_label}{navigation}",
            offer.terms()?.summary(),
            receipt.outpoint().transaction_id,
        );
        let controls =
            if !receipt.is_guest() && (current_claim.is_some() || activation.is_some()) { "Guest joined your offer." } else { "" };
        let (activity, warning) = notice.panels(controls, notice.text());
        terminal.draw_with_panels(&frame, Some(&activity), warning)?;
        let key = terminal.arena_key(Duration::from_millis(100))?;
        if key == Some(PromptKey::Enter) && can_open {
            return Ok(MatchAction::Open(receipt.outpoint()));
        }
        if key.is_none() && auto_launch {
            if let Some(activation) = launchable {
                return Ok(MatchAction::Launch(Box::new((activation.clone(), None))));
            }
            if pair_ready && !receipt.is_guest() {
                let (activation, tx) = arena.unwrap().prepare_activation(current_claim.unwrap(), live_daa)?;
                return Ok(MatchAction::Launch(Box::new((activation, Some(tx)))));
            }
        }
        match key {
            Some(PromptKey::Back | PromptKey::Exit) => return Ok(MatchAction::Return(String::new())),
            Some(PromptKey::Previous) => index = index.saturating_sub(1),
            Some(PromptKey::Next) => index = (index + 1).min(matches.len() - 1),
            Some(PromptKey::Enter) if focus.is_some() && ready_to_signal.is_some() && !queues_ready => {
                let terms = offer.terms()?;
                return Ok(MatchAction::Prepare {
                    wager: u64::from(terms.stake_kas) * 100_000_000,
                    guest: receipt.is_guest(),
                    outpoint: receipt.outpoint(),
                });
            }
            None if send_ready => {
                let claim = ready_to_signal.unwrap();
                ready_attempts += 1;
                notice = match signal_ready(c, player, connection, claim, terminal).await {
                    Ok(intent) => {
                        local_ready = Some(intent);
                        Feedback::Status(format!("Ready sent. Network fee {} KAS.", menu::format_kas(intent.fee)))
                    }
                    Err(error) => {
                        ready_failed = true;
                        Feedback::Warning(error.to_string())
                    }
                };
            }
            Some(PromptKey::Enter) if action.is_some() => {
                let node = connection.get(c).await?;
                let output = receipt.recover(&node, player).await?.ok_or("This output has already been spent or reorganized.")?;
                let (tx, _, _, fee) =
                    node::queue_sets::funded_transaction(c, &[], |_, fee| Ok((output.transaction(player, live_daa, fee)?, ())))?;
                transaction_mass(&tx)?;
                let body = format!("Return {} KAS\nNetwork fee: {} KAS", menu::format_kas(tx.outputs[0].value), menu::format_kas(fee));
                if !menu::operation_review_on(terminal, output.label(), &body, None)? {
                    return Ok(MatchAction::Return(String::new()));
                }
                receipt.record_recovery(Path::new("."), player, &tx)?;
                let id = connection.submit(&node, &tx).await?;
                return Ok(MatchAction::Return(format!("Recovery submitted · {id}")));
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kaspa_consensus_core::Hash;

    #[test]
    fn arena_status_and_warning_use_distinct_footer_colors() {
        use kaspa_pong::terminal::{RowStyle, ScreenFrame};

        let status = Feedback::Status("Guest joined your offer.".into());
        let warning = Feedback::Warning("Could not send Ready.".into());
        for (feedback, style) in [(status, RowStyle::Activity), (warning, RowStyle::Alert)] {
            let (activity, banner) = feedback.panels("Esc: back", feedback.text());
            let frame = ScreenFrame::compose("PONG ARENA", Some(&activity), banner, (60, 8));
            assert_eq!(frame.rows.last().unwrap().style, style);
            assert_eq!(frame.rows.last().unwrap().text.trim(), feedback.text());
        }
    }

    #[test]
    fn automatic_launch_requires_fresh_local_readiness_for_that_claim() {
        let claim = TransactionOutpoint::new(Hash::from_bytes([1; 32]), 0);
        let other = TransactionOutpoint::new(Hash::from_bytes([2; 32]), 0);
        let ready = ReadyIntent { claim, issued: 1_000, fee: 0 };
        assert!(ready.active_for(claim, 1_000 + READY_WINDOW_DAA - 1));
        assert!(!ready.active_for(other, 1_001));
        assert!(!ready.active_for(claim, 999));
        assert!(!ready.active_for(claim, 1_000 + READY_WINDOW_DAA));
    }

    #[test]
    fn new_match_action_is_visible_while_history_is_loading_and_the_list_is_empty() {
        use secp256k1::{SECP256K1, SecretKey};

        let key = Keypair::from_secret_key(SECP256K1, &SecretKey::from_slice(&[4; 32]).unwrap());
        let player = key.x_only_public_key().0;
        let arena = arena_frame("Checking newest offers", &[], 0, 7, player, 39, 1000).unwrap();
        let frame = kaspa_pong::terminal::ScreenFrame::compose(&arena, Some(ARENA_FOOTER), None, (40, 8));
        assert!(frame.rows.iter().any(|row| row.text.contains("Create public invitation")));
    }

    #[test]
    fn arena_keeps_the_same_actions_while_scanning_any_network() {
        let key = Keypair::from_secret_key(&secp256k1::SECP256K1, &secp256k1::SecretKey::from_slice(&[4; 32]).unwrap());
        let player = key.x_only_public_key().0;
        for network in ["mainnet", "testnet-10"] {
            let status = format!("Checking newest offers on {network}…");
            let frame = arena_frame(&status, &[], 3, 16, player, 79, 0).unwrap();
            for action in ["1  Create public invitation", "2  Create private game", "3  Join private game by code", "4  My matches"] {
                assert!(frame.contains(action));
            }
            assert!(frame.contains(&status));
        }
    }

    #[test]
    fn every_action_can_be_selected_before_discovery_finishes() {
        let mut selection = Selection::default();
        for (index, action) in [Selection::Publish, Selection::Host, Selection::Join, Selection::Matches].into_iter().enumerate() {
            selection.follow(&[]);
            assert_eq!(selection.index(&[]), index);
            assert_eq!(selection, action);
            selection.move_by(&[], 1);
        }
        selection.move_by(&[], -1);
        assert_eq!(selection, Selection::Matches);
        assert_eq!(remaining(1600, 1000), "1:00");
        assert_eq!(remaining(1600, 1599), "0:01");
        assert_eq!(remaining(1600, 1601), "0:00");
    }
    #[test]
    fn selection_pages_to_the_end_and_keeps_its_offer_when_rows_move() {
        let mut ids = (0..10_000).map(|i| TransactionOutpoint::new(Hash::from_bytes([1; 32]), i)).collect::<Vec<_>>();
        let mut selection = Selection::default();
        selection.follow(&ids);
        for _ in 0..1_000 {
            selection.move_by(&ids, 12);
        }
        assert_eq!(selection, Selection::Matches);
        selection.move_by(&ids, -1);
        let selected = selection;
        ids.rotate_right(40);
        selection.follow(&ids);
        assert_eq!(selection, selected);
        ids.remove(selection.index(&ids) - ACTIONS.len());
        selection.follow(&ids);
        assert_eq!(selection, Selection::Matches);
    }
    #[test]
    fn standard_and_custom_rows_show_summary_before_extended_details() {
        use kaspa_consensus_core::{Hash, tx::UtxoEntry};
        use kaspa_pong::engine::{Funding, GameSpeed, p2pk};
        use node::{invitations::GameTerms, tracker::AcceptedTx};
        use secp256k1::{SECP256K1, SecretKey};
        let player = Keypair::from_secret_key(SECP256K1, &SecretKey::from_slice(&[4; 32]).unwrap());
        let funding = Funding {
            outpoint: TransactionOutpoint::new(Hash::from_bytes([2; 32]), 0),
            utxo: UtxoEntry::new(1_000_000_000, p2pk(&pubkey(&player)), 100, false, None),
        };
        let make = |speed, win_score| {
            let terms = GameTerms { speed, ball_count: 3, win_score, stake_kas: 5 };
            let offer = PublicOffer::create("mainnet", &player, terms, 1000, 600).unwrap();
            let tx = offer.publish(&player, MARKER, std::slice::from_ref(&funding), 50_000).unwrap();
            LiveOffer::from_accepted("mainnet", &AcceptedTx { tx, inputs: vec![funding.utxo.clone()] }, 1010).unwrap()
        };
        let standard = make(GameSpeed::Fast, 6);
        let custom = make(GameSpeed::Manual(11), 3);
        let offers = [&standard, &custom];
        let public = player.x_only_public_key().0;
        let list = arena_frame("Ready", &offers, ACTIONS.len() + 1, 12, public, 79, 1010).unwrap();
        assert!(list.contains("Fast · 3 balls · 5 KAS each · Yours"));
        assert!(list.contains(" · Custom · Yours"));
        assert!(!list.contains("First to"));
        let details = arena_frame("Ready", &offers, ACTIONS.len() + 1, 23, public, 39, 1010).unwrap();
        assert!(details.contains("First to 3 · 11 DAA per ball step"));
        assert!(details.contains("CODE: "));
        for height in [7, 8, 12, 18, 23, 40] {
            let bottom = arena_frame("Ready", &offers, 5, height, public, 79, 1010).unwrap();
            assert_eq!(bottom.lines().count(), height);
            assert_eq!(bottom.lines().last(), Some("› 4  My matches"));
            assert!(bottom.contains("Create private game"));
            assert!(!bottom.contains("P  Create"));
        }
    }
}
