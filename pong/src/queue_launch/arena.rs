use super::{Config, Result, Service, Wallet, menu, node};
use kaspa_consensus_core::tx::{Transaction, TransactionOutpoint};
use kaspa_pong::{
    engine::{pubkey, transaction_mass},
    terminal::{PromptKey, Terminal},
};
use node::{
    matchmaking::{
        Activation, Arena, ArenaWatch, LiveOffer, MAX_OFFER_LIFETIME_DAA, NETWORK, PublicOffer, RELEASE_FEE, Ready, Receipt,
    },
    rpc::startup::Connection,
};
use secp256k1::Keypair;
use std::{fmt::Write, path::Path, sync::Arc, time::Duration};
use tokio::sync::{mpsc, watch};

const MARKER: u64 = 100_000_000;
const TITLE: &str = "PONG ARENA · TESTNET-10";
type Snapshot = (Arc<Arena>, u64);

#[derive(Default)]
struct Update {
    snapshot: Option<Snapshot>,
    status: String,
}

struct RefreshTask(tokio::task::JoinHandle<()>);

impl Drop for RefreshTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Default)]
struct Selection {
    outpoint: Option<TransactionOutpoint>,
    index: usize,
}

impl Selection {
    fn follow(&mut self, ids: &[TransactionOutpoint]) {
        self.index = self
            .outpoint
            .and_then(|id| ids.iter().position(|&current| id == current))
            .unwrap_or_else(|| self.index.min(ids.len().saturating_sub(1)));
        self.outpoint = ids.get(self.index).copied();
    }

    fn move_by(&mut self, ids: &[TransactionOutpoint], delta: isize) {
        self.index = self.index.saturating_add_signed(delta).min(ids.len().saturating_sub(1));
        self.outpoint = ids.get(self.index).copied();
    }
}

async fn catch_up(mut connection: Connection, config: Config) -> std::result::Result<ArenaWatch, String> {
    let node = connection.get(&config).await.map_err(|error| error.to_string())?;
    tokio::time::timeout(Duration::from_secs(150), ArenaWatch::open(&node))
        .await
        .map_err(|_| "history scan timed out".to_string())?
        .map_err(|error| error.to_string())
}

async fn refresh(mut connection: Connection, config: Config, mut requested: mpsc::Receiver<()>, updates: watch::Sender<Update>) {
    let mut history = Some(Box::pin(catch_up(connection.clone(), config.clone())));
    let mut history_error = None;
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
                        history_error = None;
                    }
                    Err(error) => history_error = Some(error),
                }
            }
            request = requested.recv() => {
                if request.is_none() {
                    return;
                }
                if !complete && history.is_none() {
                    history = Some(Box::pin(catch_up(connection.clone(), config.clone())));
                    history_error = None;
                }
            }
            _ = ticks.tick() => {},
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
        let status = match result {
            Ok(next) => {
                snapshot = Some(next);
                if complete {
                    "Following accepted offers".into()
                } else if let Some(error) = &history_error {
                    format!("Following new offers · earlier offers unavailable: {error}")
                } else {
                    "Following new offers · checking earlier offers…".into()
                }
            }
            Err(error) => {
                if error.starts_with("the arena cursor was reorganized") {
                    chain = None;
                    snapshot = None;
                    complete = false;
                    if history.is_none() {
                        history = Some(Box::pin(catch_up(connection.clone(), config.clone())));
                        history_error = None;
                    }
                }
                format!("Refresh stalled · {error}")
            }
        };
        if updates.send(Update { snapshot: snapshot.clone(), status }).is_err() {
            return;
        }
    }
}

enum MatchAction {
    Return(String),
    Prepare { wager: u64, guest: bool },
    Launch(Box<(Activation, Option<Transaction>)>),
}

pub async fn open(c: &Config, wallet: &Wallet, connection: &mut Connection, settings: &mut menu::GameSettings) -> Result<()> {
    let player = &wallet.player;
    if c.network != NETWORK {
        return Err("Arena is available on Testnet-10".into());
    }
    let mut terminal = Terminal::new()?;
    terminal.begin_prompt()?;
    let (request, requested) = mpsc::channel(1);
    let (updates, state) = watch::channel(Update { snapshot: None, status: "Finding recent offers on Testnet-10…".into() });
    let _task = RefreshTask(tokio::spawn(refresh(connection.clone(), c.clone(), requested, updates)));
    let mut selection = Selection::default();
    let mut details = false;
    let mut feedback = String::new();
    loop {
        let (status, snapshot) = {
            let update = state.borrow();
            (update.status.clone(), update.snapshot.clone())
        };
        let (width, height) = crossterm::terminal::size().unwrap_or((80, 24));
        let width = usize::from(width.saturating_sub(1)).max(1);
        let footer = if width >= 62 {
            "↑/↓ Select · PgUp/PgDn Page · Enter/D Details\nP Post · C Claim · M My matches · R Refresh · Esc Back"
        } else {
            "↑/↓ Select · PgUp/PgDn Page · D Details\nP Post · C Claim · M My matches\nR Refresh · Esc Back"
        };
        let clean_feedback = feedback.replace('\n', " ");
        let notice = super::network_ui::wrap_rematch_frame(&clean_feedback, width).lines().take(2).collect::<Vec<_>>().join("\n");
        let notice = (!notice.is_empty()).then_some(notice.as_str());
        let reserved_rows = 6
            + footer.lines().count()
            + notice.map_or(0, |text| text.lines().count())
            + usize::from(details) * (4 + 68_usize.div_ceil(width));
        let page = usize::from(height).saturating_sub(reserved_rows).max(1);
        let mut offers = snapshot.as_ref().map_or_else(Vec::new, |(arena, daa)| arena.offers(*daa).collect::<Vec<_>>());
        offers.sort_by_key(|offer| {
            let cell = offer.cell();
            (std::cmp::Reverse(cell.utxo.block_daa_score), cell.outpoint.transaction_id)
        });
        let ids = offers.iter().map(|offer| offer.cell().outpoint).collect::<Vec<_>>();
        selection.follow(&ids);

        let frame = arena_frame(&status, &offers, selection.index, page, details, player.x_only_public_key().0, width)?;
        terminal.draw_with_panels(&frame, Some(footer), notice)?;
        match terminal.arena_key(Duration::from_millis(100))? {
            Some(PromptKey::Back | PromptKey::Exit | PromptKey::Character('q' | 'Q')) => return Ok(()),
            Some(PromptKey::Previous) => selection.move_by(&ids, -1),
            Some(PromptKey::Next) => selection.move_by(&ids, 1),
            Some(PromptKey::Character('[')) => selection.move_by(&ids, -(page as isize)),
            Some(PromptKey::Character(']')) => selection.move_by(&ids, page as isize),
            Some(PromptKey::Enter | PromptKey::Character('d' | 'D')) if !offers.is_empty() => details = !details,
            Some(PromptKey::Character('r' | 'R')) => {
                let _ = request.try_send(());
                feedback = "Refresh requested.".into();
            }
            Some(PromptKey::Character('p' | 'P')) => {
                feedback = match post(c, player, connection, *settings, &terminal).await {
                    Ok(true) => "Offer submitted. It will appear once confirmed.".into(),
                    Ok(false) => String::new(),
                    Err(error) => error.to_string(),
                };
                let _ = request.try_send(());
                terminal.begin_prompt()?;
            }
            Some(PromptKey::Character('c' | 'C')) => {
                if let Some(offer) = offers.get(selection.index) {
                    feedback = match claim_offer(c, player, connection, offer, &terminal).await {
                        Ok(true) => "Claim submitted. The accepted spend takes the seat.".into(),
                        Ok(false) => String::new(),
                        Err(error) => error.to_string(),
                    };
                    let _ = request.try_send(());
                    terminal.begin_prompt()?;
                }
            }
            Some(PromptKey::Character('m' | 'M')) => {
                let service = super::service(c, Some(wallet), connection)?;
                feedback = match my_matches(c, player, connection, &terminal, &state, &service).await {
                    Ok(MatchAction::Return(message)) => message,
                    Ok(MatchAction::Prepare { wager, guest }) => {
                        drop(terminal);
                        let result = super::create_set(&service, wager, super::interactive(false), guest).await;
                        terminal = Terminal::new()?;
                        match result {
                            Ok(Some(_)) => "Queues ready. Open My matches and signal Ready.".into(),
                            Ok(None) => "Queue setup cancelled.".into(),
                            Err(error) => error.to_string(),
                        }
                    }
                    Ok(MatchAction::Launch(launch)) => {
                        let (activation, release) = *launch;
                        drop(terminal);
                        match super::launch_public(service, activation, release, connection, settings).await {
                            Ok(()) => return Ok(()),
                            Err(error) => {
                                terminal = Terminal::new()?;
                                error.to_string()
                            }
                        }
                    }
                    Err(error) => error.to_string(),
                };
                let _ = request.try_send(());
                terminal.begin_prompt()?;
            }
            _ => {}
        }
    }
}

fn arena_frame(
    status: &str,
    offers: &[&LiveOffer],
    index: usize,
    page: usize,
    details: bool,
    player: secp256k1::XOnlyPublicKey,
    width: usize,
) -> Result<String> {
    let mut frame = format!("{TITLE}\n{status}\n\n");
    if offers.is_empty() {
        frame.push_str(if status.starts_with("Finding") || status.contains("checking earlier offers") {
            "You can browse new offers while the history scan runs.\n"
        } else {
            "No open offers found.\n"
        });
        return Ok(frame);
    }
    let start = (index / page) * page;
    let _ = writeln!(frame, "Offers {}–{} of {}\n", start + 1, (start + page).min(offers.len()), offers.len());
    for (row, offer) in offers.iter().enumerate().skip(start).take(page) {
        let offer = &offer.cell().state;
        let terms = offer.terms()?;
        let pointer = if row == index { "›" } else { " " };
        let kind = if offer.is_standard()? { "" } else { " · Custom" };
        let yours = if offer.host() == player { " · Yours" } else { "" };
        let balls = if terms.ball_count == 1 { "ball" } else { "balls" };
        let _ = writeln!(
            frame,
            "{pointer} {} · {} {balls} · {} KAS each{kind}{yours}",
            terms.speed.label(),
            terms.ball_count,
            terms.stake_kas
        );
    }
    if details && let Some(offer) = offers.get(index) {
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
    Ok(frame)
}

async fn post(
    c: &Config,
    player: &Keypair,
    connection: &mut Connection,
    settings: menu::GameSettings,
    terminal: &Terminal,
) -> Result<bool> {
    terminal.draw_with_panels(TITLE, Some("Preparing offer…"), None)?;
    let node = connection.get(c).await?;
    let daa = node.info().await?.virtual_daa_score;
    let offer = PublicOffer::create(player, settings.terms(), daa, MAX_OFFER_LIFETIME_DAA)?;
    let reserved = node::reservations::reserved()?;
    let coins = node.funding_candidates(&pubkey(player), 1, c.coinbase_maturity_daa, &reserved).await?;
    if coins.iter().fold(0_u64, |balance, coin| balance.saturating_add(coin.utxo.amount)) <= MARKER {
        return Err("Posting needs 1 KAS for the refundable output, plus a network fee.".into());
    }
    let (tx, _, used, fee) =
        node::queue_sets::funded_transaction(c, &coins, |coins, fee| Ok((offer.publish(player, MARKER, coins, fee)?, ())))?;
    let inputs = node::reservations::Claim::inputs(used.iter().map(|coin| coin.outpoint).collect())?;
    let terms = offer.terms()?.summary();
    let body = format!(
        "{terms}\n\nRefundable offer output: {} KAS\nNetwork fee: {} KAS\nYour wager stays in your wallet.\nExpires in about 10 minutes.",
        menu::format_kas(MARKER),
        menu::format_kas(fee),
    );
    if !menu::operation_review_on(terminal, "POST PUBLIC OFFER", &body, None)? {
        return Ok(false);
    }
    if node.info().await?.virtual_daa_score >= offer.expiry_daa() {
        return Err("The offer expired during approval. Press P to prepare a new one.".into());
    }
    let receipt = Receipt::publication(tx, &offer);
    receipt.save(Path::new("."), player)?;
    let result = connection.submit(&node, receipt.transaction()).await;
    drop(inputs);
    result?;
    Ok(true)
}

async fn claim_offer(
    c: &Config,
    player: &Keypair,
    connection: &mut Connection,
    offer: &LiveOffer,
    terminal: &Terminal,
) -> Result<bool> {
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

This holds your {} KAS wager while the host is away.
Open My matches to signal Ready. Both players must confirm.
If the match does not launch, use My matches to recover the wager.
Network fee: {} KAS",
        terms.summary(),
        terms.stake_kas,
        menu::format_kas(fee)
    );
    if !menu::operation_review_on(terminal, "CLAIM PUBLIC OFFER", &body, None)? {
        return Ok(false);
    }
    if node.info().await?.virtual_daa_score >= cell.state.expiry_daa() {
        return Err("This offer expired during approval.".into());
    }
    let receipt = Receipt::claim(tx, &cell.state, player.x_only_public_key().0);
    receipt.save(Path::new("."), player)?;
    let result = connection.submit(&node, receipt.transaction()).await;
    drop(inputs);
    result?;
    Ok(true)
}

async fn signal_ready(
    c: &Config,
    player: &Keypair,
    connection: &mut Connection,
    claim: &node::matchmaking::AcceptedClaim,
    terminal: &Terminal,
) -> Result<bool> {
    let node = connection.get(c).await?;
    if !claim.is_live(&node).await? {
        return Err("This claim has already been spent or reorganized. Refresh My matches.".into());
    }
    let reserved = node::reservations::reserved()?;
    let coins = node.funding_candidates(&pubkey(player), 1, c.coinbase_maturity_daa, &reserved).await?;
    let initial_daa = node.info().await?.virtual_daa_score;
    let (_, _, _, fee) = node::queue_sets::funded_transaction(c, &coins, |coins, fee| {
        let preview = Ready::sign(claim, claim.readiness_round(), player, initial_daa)?;
        Ok((preview.publish(player, coins, fee)?, ()))
    })?;
    let body = format!(
        "Tell your opponent you are ready. Your signal stays fresh for about 30 seconds.\nThis authorizes the release of the wager to the guest wallet once both players are ready.\nReadiness fee: {} KAS\nWager release fee, paid from the held wager: {} KAS",
        menu::format_kas(fee),
        menu::format_kas(RELEASE_FEE)
    );
    if !menu::operation_review_on(terminal, "SIGNAL READY", &body, None)? {
        return Ok(false);
    }
    if !claim.is_live(&node).await? {
        return Err("The claim changed during review.".into());
    }
    let daa = node.info().await?.virtual_daa_score;
    let ready = Ready::sign(claim, claim.readiness_round(), player, daa)?;
    let (tx, _, used, actual_fee) =
        node::queue_sets::funded_transaction(c, &coins, |coins, fee| Ok((ready.publish(player, coins, fee)?, ())))?;
    if fee != actual_fee {
        return Err("The network fee changed. Review readiness again.".into());
    }
    let inputs = node::reservations::Claim::inputs(used.iter().map(|coin| coin.outpoint).collect())?;
    let submitted = connection.submit(&node, &tx).await;
    drop(inputs);
    submitted?;
    Ok(true)
}

async fn my_matches(
    c: &Config,
    player: &Keypair,
    connection: &mut Connection,
    terminal: &Terminal,
    updates: &watch::Receiver<Update>,
    service: &Service,
) -> Result<MatchAction> {
    let receipts = Receipt::load(Path::new("."), player)?;
    if receipts.is_empty() {
        return Ok(MatchAction::Return("No saved offers or claims for this wallet.".into()));
    }
    terminal.draw_with_panels("MY MATCHES", Some("Checking saved offers and claims…"), None)?;
    let node = connection.get(c).await?;
    let daa = node.info().await?.virtual_daa_score;
    let mut matches = Vec::new();
    for receipt in receipts {
        let offer = receipt.offer()?;
        let output = receipt.recover(&node, player).await?;
        let recovery = receipt.submitted_recovery(Path::new("."), player)?;
        matches.push((receipt, offer, output, recovery));
    }
    matches.sort_by_key(|(_, offer, _, _)| std::cmp::Reverse(offer.expiry_daa()));
    terminal.begin_prompt()?;
    let mut index = 0usize;
    let mut notice = String::new();
    let wallet_key = player.x_only_public_key().0;
    loop {
        let (receipt, offer, output, recovery) = &matches[index];
        let snapshot = updates.borrow().snapshot.clone();
        let arena = snapshot.as_ref().map(|(arena, _)| arena.as_ref());
        let live_daa = snapshot.as_ref().map_or(daa, |(_, score)| *score);
        let current_claim = arena.and_then(|arena| {
            arena.claims().find(|claim| {
                if receipt.is_guest() { claim.outpoint() == receipt.outpoint() } else { claim.offer_outpoint() == receipt.outpoint() }
            })
        });
        let activation = arena.and_then(|arena| {
            arena.activations().find(|activation| {
                if receipt.is_guest() {
                    activation.claim.outpoint() == receipt.outpoint()
                } else {
                    activation.claim.offer_outpoint() == receipt.outpoint()
                }
            })
        });
        let launchable = activation.filter(|activation| live_daa < activation.deadline);
        let pair_ready = current_claim.is_some_and(|claim| arena.is_some_and(|arena| arena.both_ready(claim, live_daa)));
        let queues_ready = !Service::available(&service.snapshot()).is_empty();
        let accepted_spend = arena.and_then(|arena| arena.spend_of(receipt.outpoint()));
        let recovery_id = recovery.as_ref().map(|tx| tx.id());
        let status = match output {
            _ if launchable.is_some() => "Both ready · wager released for launch".into(),
            _ if activation.is_some() => "Launch window closed · wager released for match entry".into(),
            _ if accepted_spend.is_some() && accepted_spend == recovery_id => {
                format!("Recovery confirmed · {}", recovery_id.unwrap())
            }
            _ if current_claim.is_some() && !receipt.is_guest() => "Claimed · offer output returned to your wallet".into(),
            _ if accepted_spend.is_some() => format!("Output spent · {}", accepted_spend.unwrap()),
            Some(output) if receipt.is_guest() => match output.expiry() {
                Some(expiry) if expiry > live_daa => format!("Claimed · wager refundable at DAA {expiry}"),
                _ => "Refund available".into(),
            },
            Some(_) if offer.expiry_daa() > live_daa => "Open · offer output can be withdrawn".into(),
            Some(_) => "Expired · offer output can be withdrawn".into(),
            None if recovery_id.is_some() => format!("Saved recovery transaction · {}", recovery_id.unwrap()),
            None => "No confirmed unspent output · pending or already spent".into(),
        };
        let action = output.as_ref().and_then(|output| {
            (accepted_spend.is_none() && output.expiry().is_none_or(|expiry| expiry <= live_daa)).then_some(output.label())
        });
        let readiness = current_claim
            .and_then(|claim| {
                let arena = arena?;
                if live_daa >= claim.expiry_daa() {
                    return None;
                }
                let theirs = if receipt.is_guest() { claim.host() } else { claim.guest() };
                let status = if arena.both_ready(claim, live_daa) {
                    if receipt.is_guest() {
                        "Both ready · waiting for host to open the court"
                    } else {
                        "Both ready · open the court now"
                    }
                } else if arena.ready_for(claim, wallet_key, live_daa) {
                    "You are ready · waiting for opponent"
                } else if arena.ready_for(claim, theirs, live_daa) {
                    "Opponent is ready · waiting for you"
                } else {
                    "Waiting for both players"
                };
                let action = if queues_ready {
                    "Y: signal Ready (network fee applies)"
                } else {
                    "O: prepare reusable queues before signaling Ready"
                };
                Some(format!("\n{status}\n{action}"))
            })
            .unwrap_or_default();
        let role = if receipt.is_guest() { "Guest" } else { "Host" };
        let action_label = if launchable.is_some() {
            "Enter: enter public match\n".into()
        } else if pair_ready && !receipt.is_guest() {
            "Enter: open public match\n".into()
        } else {
            action.map_or_else(String::new, |label| format!("Enter: {label}\n"))
        };
        let frame = format!(
            "MY MATCHES\n\n{} of {} · {role}\n{}\n{status}{readiness}\n\nTransaction\n{}\n\n{action_label}↑/↓: browse · Esc: back",
            index + 1,
            matches.len(),
            offer.terms()?.summary(),
            receipt.outpoint().transaction_id,
        );
        terminal.draw_with_panels(&frame, None, (!notice.is_empty()).then_some(notice.as_str()))?;
        match terminal.arena_key(Duration::from_millis(100))? {
            Some(PromptKey::Back | PromptKey::Exit) => return Ok(MatchAction::Return(String::new())),
            Some(PromptKey::Previous) => index = index.saturating_sub(1),
            Some(PromptKey::Next) => index = (index + 1).min(matches.len() - 1),
            Some(PromptKey::Character('o' | 'O')) if current_claim.is_some() && !queues_ready => {
                let terms = offer.terms()?;
                return Ok(MatchAction::Prepare { wager: u64::from(terms.stake_kas) * 100_000_000, guest: receipt.is_guest() });
            }
            Some(PromptKey::Character('y' | 'Y')) if queues_ready => {
                if let Some(claim) = current_claim.filter(|claim| live_daa < claim.expiry_daa()) {
                    notice = match signal_ready(c, player, connection, claim, terminal).await {
                        Ok(true) => "Readiness sent · waiting for acceptance".into(),
                        Ok(false) => String::new(),
                        Err(error) => error.to_string(),
                    };
                    terminal.begin_prompt()?;
                }
            }
            Some(PromptKey::Enter) if launchable.is_some() => {
                return Ok(MatchAction::Launch(Box::new((launchable.unwrap().clone(), None))));
            }
            Some(PromptKey::Enter) if pair_ready && !receipt.is_guest() => {
                let (activation, tx) = arena.unwrap().prepare_activation(current_claim.unwrap(), live_daa)?;
                return Ok(MatchAction::Launch(Box::new((activation, Some(tx)))));
            }
            Some(PromptKey::Enter) if action.is_some() => {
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
    fn selection_pages_to_the_end_and_keeps_its_offer_when_rows_move() {
        let mut ids = (0..10_000).map(|i| TransactionOutpoint::new(Hash::from_bytes([1; 32]), i)).collect::<Vec<_>>();
        let mut selection = Selection::default();
        selection.follow(&ids);
        for _ in 0..1_000 {
            selection.move_by(&ids, 12);
        }
        assert_eq!(selection.index, ids.len() - 1);
        let selected = selection.outpoint;
        ids.rotate_right(40);
        selection.follow(&ids);
        assert_eq!(selection.outpoint, selected);
        ids.remove(selection.index);
        selection.follow(&ids);
        assert_ne!(selection.outpoint, selected);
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
            let offer = PublicOffer::create(&player, terms, 1000, 2000).unwrap();
            let tx = offer.publish(&player, MARKER, std::slice::from_ref(&funding), 50_000).unwrap();
            LiveOffer::from_accepted(&AcceptedTx { tx, inputs: vec![funding.utxo.clone()] }, 1010).unwrap()
        };
        let standard = make(GameSpeed::Fast, 6);
        let custom = make(GameSpeed::Manual(9), 3);
        let offers = [&standard, &custom];
        let public = player.x_only_public_key().0;
        let list = arena_frame("Ready", &offers, 1, 12, false, public, 79).unwrap();
        assert!(list.contains("Fast · 3 balls · 5 KAS each · Yours"));
        assert!(list.contains(" · Custom · Yours"));
        assert!(!list.contains("First to"));
        let details = arena_frame("Ready", &offers, 1, 8, true, public, 39).unwrap();
        assert!(details.contains("First to 3 · 9 DAA per ball step"));
        assert!(details.contains("CODE: "));
    }
}
