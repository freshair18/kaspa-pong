//! Immediate menu choices; player keys and game codes use explicit text entry.
use super::{
    engine::GameSpeed,
    node::wallet::Wallet,
    terminal::{PasswordInput, PromptKey, RecoveryInput},
};
use std::{
    fmt::Write as _,
    io::{self, BufRead, IsTerminal, Write},
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GameSettings {
    pub speed: GameSpeed,
    pub invitation_seconds: u16,
    pub ball_count: u8,
    /// Zero selects the default winning score for the ball count.
    pub goal_limit: u8,
    pub stake_kas: u8,
    pub big_scores: bool,
}
impl Default for GameSettings {
    fn default() -> Self {
        Self { speed: GameSpeed::Fast, ball_count: 3, goal_limit: 0, stake_kas: 5, big_scores: true, invitation_seconds: 60 }
    }
}
impl GameSettings {
    pub fn validate(self) -> super::engine::Result<()> {
        if !(1..=15).contains(&self.speed.tick_daa()) {
            return Err("game speed requires 1–15 DAA per tick".into());
        }
        if !(1..=8).contains(&self.ball_count) || self.goal_limit > 15 {
            return Err("game settings require 1–8 balls and winning goals from 0 (Auto) to 15".into());
        }
        if !(5..=254).contains(&self.stake_kas) {
            return Err("wager must be 5–254 whole KAS per player".into());
        }
        Ok(())
    }
    pub fn win_score(self) -> u8 {
        if self.goal_limit != 0 {
            return self.goal_limit;
        }
        super::engine::default_win_score(i64::from(self.ball_count)) as u8
    }
    pub fn terms(self) -> crate::node::invitations::GameTerms {
        crate::node::invitations::GameTerms {
            speed: self.speed,
            ball_count: self.ball_count,
            win_score: self.win_score(),
            stake_kas: self.stake_kas,
        }
    }
    fn goals_label(self) -> String {
        if self.goal_limit == 0 {
            format!("First to {} goals · Auto", self.win_score())
        } else {
            format!("First to {} goals", self.goal_limit)
        }
    }
    fn summary(self) -> String {
        format!(
            "{}, {} ball{}, {}",
            self.speed.label(),
            self.ball_count,
            if self.ball_count == 1 { "" } else { "s" },
            self.goals_label()
        )
    }
}

pub enum Balance {
    Loading,
    Unavailable,
    Coins { coins: Vec<super::engine::Funding>, daa: Option<u64>, coinbase_maturity: u64 },
}
pub enum OtherAddressBalance {
    NotApplicable,
    Scanning,
    Known(Balance),
    Unavailable,
}
pub struct MenuIdentity {
    pub wallet_name: String,
    pub public_key: String,
    pub address: String,
    pub network: String,
    pub balance: std::sync::Arc<std::sync::Mutex<Balance>>,
    pub other_balance: std::sync::Arc<std::sync::Mutex<OtherAddressBalance>>,
}
pub fn format_kas(amount: u64) -> String {
    let fraction = format!("{:08}", amount % 100_000_000);
    let fraction = fraction.trim_end_matches('0');
    if fraction.is_empty() { format!("{}", amount / 100_000_000) } else { format!("{}.{fraction}", amount / 100_000_000) }
}
fn balance_amount(balance: &Balance, reserved: Option<&[kaspa_consensus_core::tx::TransactionOutpoint]>) -> Option<u64> {
    let Balance::Coins { coins, daa, coinbase_maturity } = balance else {
        return None;
    };
    coins
        .iter()
        .filter(|coin| {
            if let Some(reserved) = reserved {
                !reserved.contains(&coin.outpoint) && super::node::wallet::mature_wallet_coin(coin, *daa, *coinbase_maturity)
            } else {
                super::node::wallet::ordinary_confirmed_coin(coin)
            }
        })
        .try_fold(0u64, |sum, coin| sum.checked_add(coin.utxo.amount))
}

fn balance_text(
    balance: &Balance,
    reserved: Option<&[kaspa_consensus_core::tx::TransactionOutpoint]>,
    other_amount: Option<u64>,
) -> String {
    if matches!(balance, Balance::Loading) {
        return "Loading...".into();
    }
    balance_amount(balance, reserved)
        .and_then(|amount| amount.checked_add(other_amount?))
        .map_or_else(|| "Unavailable".into(), |amount| format!("{} KAS", format_kas(amount)))
}

#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    Host,
    Join,
    Arena,
    Configure,
    Send,
    Queues,
    Consolidate,
    Resume,
    ShowRecoveryPhrase,
    ConfigureFee,
    ConfigurePlayback,
    ConfigureBroadcast,
    ConfigureAutoAccept,
    ConfigureReserveTarget,
    ConfigureMoveBatching,
    ConfigureExpiry,
    Logout,
}
#[derive(Debug, PartialEq, Eq)]
pub enum Prompt<T> {
    Selected(T),
    Back,
    Exit,
}

fn line(input: &mut impl BufRead, out: &mut impl Write, label: &str) -> io::Result<Option<String>> {
    write!(out, "{label}")?;
    out.flush()?;
    let mut value = String::new();
    if input.read_line(&mut value)? == 0 {
        return Ok(None);
    }
    let value = value.trim().to_string();
    Ok(if value.eq_ignore_ascii_case("q") || value == "\u{1b}" { None } else { Some(value) })
}
pub fn action(
    input: &mut impl BufRead,
    out: &mut impl Write,
    settings: GameSettings,
    broadcast_nodes: usize,
) -> io::Result<Option<Action>> {
    let mut page = MenuPage::Main;
    loop {
        writeln!(out, "{}", navigation_frame(page, None, settings, broadcast_nodes))?;
        let Some(value) = line(input, out, "Choose: ")? else {
            if page == MenuPage::Main {
                return Ok(None);
            }
            page = page.parent();
            if input.fill_buf()?.is_empty() {
                return Ok(None);
            }
            continue;
        };
        let key = match value.to_ascii_lowercase().as_str() {
            "host" if page == MenuPage::Main => return Ok(Some(Action::Host)),
            "join" if page == MenuPage::Main => return Ok(Some(Action::Join)),
            "play" => '1',
            "configure" => '2',
            "hints" => '5',
            "log out" | "logout" => '6',
            value if value.chars().count() == 1 => value.chars().next().unwrap(),
            _ => {
                writeln!(out, "Choose one of the listed options.")?;
                continue;
            }
        };
        let previous = page;
        match navigation_key(&mut page, PromptKey::Character(key)) {
            Some(Prompt::Selected(action)) => return Ok(Some(action)),
            Some(Prompt::Back | Prompt::Exit) => return Ok(None),
            None if page == previous => writeln!(out, "Choose one of the listed options.")?,
            None => {}
        }
    }
}

pub fn speed(input: &mut impl BufRead, out: &mut impl Write) -> io::Result<Option<GameSpeed>> {
    let mut settings = GameSettings::default();
    let mut page = ConfigurePage::Speed;
    loop {
        writeln!(out, "{}", configure_frame(settings, page))?;
        let Some(value) = line(input, out, "Choose: ")? else {
            if page == ConfigurePage::ManualSpeed {
                page = ConfigurePage::Speed;
                continue;
            }
            return Ok(None);
        };
        let mut chars = value.chars();
        if let Some(ch) = chars.next()
            && chars.next().is_none()
        {
            configure_key(&mut settings, &mut page, PromptKey::Character(ch));
            if page == ConfigurePage::Overview {
                return Ok(Some(settings.speed));
            }
        }
    }
}
#[derive(Default)]
struct MenuSelection {
    selected: usize,
    top: usize,
}

impl MenuSelection {
    fn options(frame: &str, keys: &str) -> Vec<(usize, char)> {
        frame
            .lines()
            .enumerate()
            .filter_map(|(row, text)| {
                let text = text.trim_start_matches([' ', '>', '›']);
                let mut chars = text.chars();
                let ch = chars.next()?;
                let gap = chars.next()?;
                let second_gap = chars.next()?;
                (keys.contains(ch.to_ascii_lowercase()) && gap.is_whitespace() && second_gap.is_whitespace()).then_some((row, ch))
            })
            .collect()
    }

    fn draw(&mut self, frame: &str, keys: &str, notice: Option<&str>, terminal: &super::terminal::Terminal) -> io::Result<()> {
        let mut rows = frame.lines().map(str::to_owned).collect::<Vec<_>>();
        let options = Self::options(frame, keys);
        let height = usize::from(crossterm::terminal::size().map_or(24, |(_, h)| h))
            .saturating_sub(notice.map_or(0, |text| text.lines().count()));
        let help = usize::from(!options.is_empty() && height >= 3);
        let room = height.saturating_sub(help).max(1);
        self.selected = self.selected.min(options.len().saturating_sub(1));
        self.top = self.top.min(rows.len().saturating_sub(room));
        if let Some(&(row, _)) = options.get(self.selected) {
            if row < self.top {
                self.top = row;
            }
            if row >= self.top + room {
                self.top = row + 1 - room;
            }
            if rows[row].starts_with(' ') {
                rows[row].replace_range(..1, "›");
            } else {
                rows[row].insert_str(0, "› ");
            }
        }
        let mut visible = rows.iter().skip(self.top).take(room).map(String::as_str).collect::<Vec<_>>();
        if help > 0 {
            visible.push("↑/↓ Select · Enter Open · Esc Back");
        }
        terminal.draw_with_panels(&visible.join("\n"), None, notice)
    }

    fn key(&mut self, frame: &str, keys: &str, key: PromptKey) -> Option<PromptKey> {
        let options = Self::options(frame, keys);
        match key {
            PromptKey::Next | PromptKey::Previous if !options.is_empty() => {
                self.selected = if key == PromptKey::Next {
                    (self.selected + 1) % options.len()
                } else {
                    (self.selected + options.len() - 1) % options.len()
                };
                None
            }
            PromptKey::Next => {
                self.top = self.top.saturating_add(1);
                None
            }
            PromptKey::Previous => {
                self.top = self.top.saturating_sub(1);
                None
            }
            PromptKey::Enter if !options.is_empty() => options.get(self.selected).map(|&(_, ch)| PromptKey::Character(ch)),
            _ => Some(key),
        }
    }
}

fn speed_frame() -> &'static str {
    "Ball speed\nChoose a preset; the selected speed appears in Game settings.\n\n  1  Super Fast\n  2  Fast\n  3  Medium\n  4  Slow\n  0  Manual configure\n  Esc/q  Back · Number: choose (no Enter)"
}
fn manual_speed_frame() -> String {
    let fastest = GameSpeed::SuperFast.tick_daa();
    let slowest = GameSpeed::Slow.tick_daa();
    let choices = "123456789".chars().enumerate().map(|(i, ch)| format!("  {ch}  {} DAA", i + 1)).collect::<Vec<_>>().join("\n");
    format!(
        "Manual speed\nLower values move the balls faster. Presets range from {fastest} to {slowest} DAA per ball step.\n\n{choices}"
    )
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConfigurePage {
    Overview,
    Speed,
    ManualSpeed,
    Balls,
    Goals,
    Wager,
}
fn configure_frame(settings: GameSettings, page: ConfigurePage) -> String {
    match page {
        ConfigurePage::Overview => format!(
            "Game settings\nMatch rules come from the host. Big scores apply to your screen.\nChanges apply immediately for this session.\n\n  1  Speed ({})\n  2  Ball count ({})\n  3  First to win ({})\n  4  Wager ({} KAS per player)\n  5  Big scores ({})\n  Esc/q  Back · Number: choose (no Enter)",
            settings.speed.label(),
            settings.ball_count,
            settings.goals_label(),
            settings.stake_kas,
            if settings.big_scores { "On" } else { "Off" },
        ),
        ConfigurePage::Speed => format!("{}\nSelected: {}", speed_frame(), settings.speed.label()),
        ConfigurePage::ManualSpeed => manual_speed_frame(),
        ConfigurePage::Balls => format!(
            "Ball count (selected {})\n\n  1  One ball\n  2  Two balls\n  3  Three balls\n  4  Four balls\n  5  Five balls\n  6  Six balls\n  Esc/q  Back · Number: choose (no Enter)",
            settings.ball_count
        ),
        ConfigurePage::Wager => format!(
            "Wager per player (selected {} KAS)\n\nEnter 6–254 whole KAS, or 5 for the default.\nBoth players stake the same amount; the winner receives the pot.\nNetwork fees are additional.\n\nEnter: apply · Esc/q: back",
            settings.stake_kas
        ),
        ConfigurePage::Goals => {
            let auto = format!("Auto · First to {} goals", GameSettings { goal_limit: 0, ..settings }.win_score());
            format!(
                "First to win ({})\n\n  0  {auto}\n{}\n  Esc/q  Back · Number: choose (no Enter)",
                settings.goals_label(),
                (1..=9).map(|n| format!("  {n}  First to {n}")).collect::<Vec<_>>().join("\n")
            )
        }
    }
}
fn configure_key(settings: &mut GameSettings, page: &mut ConfigurePage, key: PromptKey) -> Option<Prompt<()>> {
    match key {
        PromptKey::Exit => return Some(Prompt::Exit),
        PromptKey::Back | PromptKey::Character('q' | 'Q' | '\u{1b}') => {
            if *page == ConfigurePage::Overview {
                return Some(Prompt::Back);
            }
            *page = if *page == ConfigurePage::ManualSpeed { ConfigurePage::Speed } else { ConfigurePage::Overview };
        }
        PromptKey::Character(ch) => match *page {
            ConfigurePage::Overview => match ch {
                '1' => *page = ConfigurePage::Speed,
                '2' => *page = ConfigurePage::Balls,
                '3' => *page = ConfigurePage::Goals,
                '4' => *page = ConfigurePage::Wager,
                '5' => settings.big_scores = !settings.big_scores,
                _ => {}
            },
            ConfigurePage::Speed if ch == '0' => *page = ConfigurePage::ManualSpeed,
            ConfigurePage::Speed => {
                let speed = match ch {
                    '1' => GameSpeed::SuperFast,
                    '2' => GameSpeed::Fast,
                    '3' => GameSpeed::Medium,
                    '4' => GameSpeed::Slow,
                    _ => return None,
                };
                settings.speed = speed;
                *page = ConfigurePage::Overview;
            }
            ConfigurePage::ManualSpeed if ch.to_digit(16).is_some_and(|n| n > 0) => {
                settings.speed = GameSpeed::from_tick_daa(i64::from(ch.to_digit(16).unwrap())).unwrap();
                *page = ConfigurePage::Overview;
            }
            ConfigurePage::Balls if ('1'..='8').contains(&ch) => {
                settings.ball_count = ch as u8 - b'0';
                *page = ConfigurePage::Overview;
            }
            ConfigurePage::Goals if ch.is_ascii_hexdigit() => {
                settings.goal_limit = ch.to_digit(16).unwrap() as u8;
                *page = ConfigurePage::Overview;
            }
            _ => {}
        },
        _ => {}
    }
    None
}
pub fn configure(input: &mut impl BufRead, out: &mut impl Write, settings: &mut GameSettings) -> io::Result<Prompt<()>> {
    settings.validate().map_err(|error| io::Error::other(error.to_string()))?;
    let mut page = ConfigurePage::Overview;
    loop {
        writeln!(out, "{}\n", configure_frame(*settings, page))?;
        write!(out, "Choose: ")?;
        out.flush()?;
        let mut value = String::new();
        if input.read_line(&mut value)? == 0 {
            return Ok(Prompt::Exit);
        }
        if page == ConfigurePage::Wager {
            if let Some(stake) = parse_wager(value.trim()) {
                settings.stake_kas = stake;
                page = ConfigurePage::Overview;
                continue;
            }
            if !matches!(value.trim(), "q" | "Q" | "\u{1b}") {
                writeln!(out, "Enter 6–254 whole KAS, or 5 for the default.")?;
                continue;
            }
        }
        let mut chars = value.trim().chars();
        if let Some(ch) = chars.next()
            && chars.next().is_none()
            && let Some(result) = configure_key(settings, &mut page, PromptKey::Character(ch))
        {
            return Ok(result);
        }
    }
}
fn configure_prompt_key(
    settings: &mut GameSettings,
    page: &mut ConfigurePage,
    key: PromptKey,
    begin_screen: impl FnOnce() -> io::Result<()>,
) -> io::Result<Option<Prompt<()>>> {
    let previous = *page;
    let result = configure_key(settings, page, key);
    if *page != previous {
        begin_screen()?;
    }
    Ok(result)
}
fn parse_wager(value: &str) -> Option<u8> {
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    value.parse::<u8>().ok().filter(|stake| (5..=254).contains(stake))
}
pub fn interactive_configure(settings: &mut GameSettings) -> io::Result<Prompt<()>> {
    if !interactive_tty() {
        return configure(&mut io::stdin().lock(), &mut io::stdout().lock(), settings);
    }
    settings.validate().map_err(|error| io::Error::other(error.to_string()))?;
    let terminal = super::terminal::Terminal::new()?;
    terminal.begin_prompt()?;
    let mut page = ConfigurePage::Overview;
    let mut draft = String::new();
    let mut invalid = false;
    let mut selection = MenuSelection::default();
    loop {
        let mut frame = configure_frame(*settings, page);
        if page == ConfigurePage::Wager {
            frame.push_str(&format!("\n\nKAS: {draft}▏"));
        }
        let keys = match page {
            ConfigurePage::Overview => "12345",
            ConfigurePage::Speed => "12340",
            ConfigurePage::ManualSpeed => "123456789abcdef",
            ConfigurePage::Balls => "123456",
            ConfigurePage::Goals => "0123456789",
            ConfigurePage::Wager => "",
        };
        let alert = invalid.then_some("Enter one of the shown values.");
        if page == ConfigurePage::Wager {
            terminal.draw_with_panels(&frame, None, alert)?;
        } else {
            selection.draw(&frame, keys, alert, &terminal)?;
        }
        let key = if page == ConfigurePage::Wager {
            terminal.prompt_text_key(std::time::Duration::from_millis(100))?
        } else {
            terminal.prompt_key(std::time::Duration::from_millis(100))?
        };
        if let Some(key) = if page == ConfigurePage::Wager { key } else { key.and_then(|key| selection.key(&frame, keys, key)) } {
            if page == ConfigurePage::Wager {
                match key {
                    PromptKey::Enter => {
                        if let Some(stake) = parse_wager(&draft) {
                            settings.stake_kas = stake;
                            page = ConfigurePage::Overview;
                            draft.clear();
                            invalid = false;
                            terminal.begin_prompt()?;
                        } else {
                            invalid = true;
                        }
                        continue;
                    }
                    PromptKey::Backspace => {
                        draft.pop();
                        invalid = false;
                        continue;
                    }
                    PromptKey::Character(ch) if !matches!(ch, 'q' | 'Q') => {
                        draft.push(ch);
                        invalid = false;
                        continue;
                    }
                    _ => {}
                }
            }
            let previous = page;
            let previous_settings = *settings;
            if let Some(result) = configure_prompt_key(settings, &mut page, key, || terminal.begin_prompt())? {
                return Ok(result);
            }
            invalid = page == previous && *settings == previous_settings;
            if page != previous {
                selection = MenuSelection::default();
                draft.clear();
            }
        }
    }
}
pub fn opponent(input: &mut impl BufRead, out: &mut impl Write) -> io::Result<Option<String>> {
    loop {
        let Some(value) = line(input, out, "Paste opponent's public key (q cancels): ")? else { return Ok(None) };
        if value.parse::<secp256k1::XOnlyPublicKey>().is_ok() {
            return Ok(Some(value));
        }
        writeln!(out, "Expected the 64-character public player key.")?;
    }
}
pub fn code(input: &mut impl BufRead, out: &mut impl Write) -> io::Result<Option<String>> {
    loop {
        let Some(value) = line(input, out, "Game code (q cancels): ")? else { return Ok(None) };
        match super::node::invitations::parse_rendezvous_code(&value) {
            Ok(_) => return Ok(Some(value)),
            Err(error) => writeln!(out, "{error}")?,
        }
    }
}
fn parse_send_amount(value: &str) -> Option<Option<u64>> {
    if value.eq_ignore_ascii_case("all") {
        return Some(None);
    }
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    if (whole.is_empty() && fraction.is_empty())
        || !whole.bytes().all(|c| c.is_ascii_digit())
        || !fraction.bytes().all(|c| c.is_ascii_digit())
        || fraction.len() > 8
    {
        return None;
    }
    let kas = if whole.is_empty() { 0 } else { whole.parse::<u64>().ok()? };
    let fraction = if fraction.is_empty() { 0 } else { fraction.parse::<u64>().ok()? * 10u64.pow((8 - fraction.len()) as u32) };
    let amount = kas.checked_mul(100_000_000)?.checked_add(fraction)?;
    (amount > 0).then_some(Some(amount))
}
fn valid_address(value: &str) -> bool {
    kaspa_addresses::Address::try_from(value).is_ok()
}
pub fn send_amount(input: &mut impl BufRead, out: &mut impl Write) -> io::Result<Prompt<Option<u64>>> {
    writeln!(out, "Send can spend reserved coins and interfere with a pending game or refund.")?;
    loop {
        let Some(value) = line(input, out, "Amount in KAS or all (q/Esc cancels): ")? else { return Ok(Prompt::Back) };
        if let Some(amount) = parse_send_amount(&value) {
            return Ok(Prompt::Selected(amount));
        }
        writeln!(out, "Enter a positive amount with up to 8 decimal places, or all.")?;
    }
}
pub fn send_address(input: &mut impl BufRead, out: &mut impl Write) -> io::Result<Option<String>> {
    loop {
        let Some(value) = line(input, out, "Destination address (q/Esc cancels): ")? else { return Ok(None) };
        if valid_address(&value) {
            return Ok(Some(value));
        }
        writeln!(out, "Enter a valid Kaspa address.")?;
    }
}
pub fn interactive_send_amount() -> io::Result<Prompt<Option<u64>>> {
    let mut label =
        "Send can spend reserved coins and interfere with a pending game or refund.\n\nAmount in KAS or all (q/Esc: cancel):";
    loop {
        match interactive_line(label)? {
            Prompt::Selected(value) => {
                if let Some(amount) = parse_send_amount(&value) {
                    return Ok(Prompt::Selected(amount));
                } else {
                    label = "Send can spend reserved coins and interfere with a pending game or refund.\n\nEnter a positive amount with up to 8 decimals, or all (q/Esc: cancel):";
                }
            }
            Prompt::Back => return Ok(Prompt::Back),
            Prompt::Exit => return Ok(Prompt::Exit),
        }
    }
}
pub fn interactive_send_address() -> io::Result<Prompt<String>> {
    let mut label = "Destination address (q/Esc: cancel):";
    loop {
        match interactive_line(label)? {
            Prompt::Selected(value) if valid_address(&value) => return Ok(Prompt::Selected(value)),
            Prompt::Selected(_) => {
                label = "Enter a valid Kaspa address (q/Esc: cancel):";
            }
            other => return Ok(other),
        }
    }
}
const SEND_FEE_MENU: &str =
    "Send transaction fee\n\n  0  Manually choose total fee\n  1  Priority\n  2  Normal\n  3  Economy\n  q/Esc  Cancel";
fn send_fee_choice(ch: char) -> Option<super::node::wallet::SendFee> {
    use super::node::{fee_policy::FeePolicy, wallet::SendFee};
    match ch {
        '1' => Some(SendFee::Estimated(FeePolicy::Priority)),
        '2' => Some(SendFee::Estimated(FeePolicy::Normal)),
        '3' => Some(SendFee::Estimated(FeePolicy::Economy)),
        _ => None,
    }
}
pub fn send_fee(input: &mut impl BufRead, out: &mut impl Write) -> io::Result<Prompt<super::node::wallet::SendFee>> {
    writeln!(out, "{SEND_FEE_MENU}")?;
    loop {
        let Some(value) = line(input, out, "Choose fee: ")? else { return Ok(Prompt::Back) };
        if value == "0" {
            loop {
                let Some(value) = line(input, out, "Total transaction fee in KAS (q cancels): ")? else { return Ok(Prompt::Back) };
                if let Some(Some(fee)) = parse_send_amount(&value) {
                    return Ok(Prompt::Selected(super::node::wallet::SendFee::Manual(fee)));
                }
                writeln!(out, "Enter a positive fee with up to 8 decimal places.")?;
            }
        }
        if value.len() == 1
            && let Some(fee) = value.chars().next().and_then(send_fee_choice)
        {
            return Ok(Prompt::Selected(fee));
        }
    }
}
pub fn interactive_send_fee() -> io::Result<Prompt<super::node::wallet::SendFee>> {
    let terminal = super::terminal::Terminal::new()?;
    terminal.begin_prompt()?;
    let mut selection = MenuSelection::default();
    loop {
        selection.draw(SEND_FEE_MENU, "0123", None, &terminal)?;
        match terminal.prompt_key(std::time::Duration::from_millis(100))?.and_then(|key| selection.key(SEND_FEE_MENU, "0123", key)) {
            Some(PromptKey::Character('0')) => {
                drop(terminal);
                let mut label = "Total transaction fee in KAS (q/Esc: cancel):";
                loop {
                    match interactive_line(label)? {
                        Prompt::Selected(value) => {
                            if let Some(Some(fee)) = parse_send_amount(&value) {
                                return Ok(Prompt::Selected(super::node::wallet::SendFee::Manual(fee)));
                            }
                            label = "Enter a positive fee in KAS with up to 8 decimals (q/Esc: cancel):";
                        }
                        Prompt::Back => return Ok(Prompt::Back),
                        Prompt::Exit => return Ok(Prompt::Exit),
                    }
                }
            }
            Some(PromptKey::Character('q' | 'Q') | PromptKey::Back | PromptKey::Exit) => return Ok(Prompt::Back),
            Some(PromptKey::Character(ch)) => {
                if let Some(fee) = send_fee_choice(ch) {
                    return Ok(Prompt::Selected(fee));
                }
            }
            _ => {}
        }
    }
}
pub fn interactive_send_result(txid: &str) -> io::Result<()> {
    let terminal = super::terminal::Terminal::new()?;
    terminal.begin_prompt()?;
    loop {
        terminal.draw_with_panels(
            &format!("Transaction submitted.\n\nTransaction ID:\n{txid}\n\nPress Enter or Esc to return to the menu."),
            None,
            None,
        )?;
        if let Some(PromptKey::Enter | PromptKey::Back | PromptKey::Exit) =
            terminal.prompt_key(std::time::Duration::from_millis(100))?
        {
            return Ok(());
        }
    }
}
pub fn interactive_send_preview(address: &str, amount: u64, fee: u64) -> io::Result<bool> {
    let terminal = super::terminal::Terminal::new()?;
    terminal.begin_prompt()?;
    loop {
        terminal.draw_with_panels(&format!("Send {} KAS\n\nTo:\n{address}\n\nTransaction fee: {} KAS\nTotal deducted: {} KAS\n\nSend may use reserved coins and disrupt a pending game or refund.\n\nEnter: send KAS    Esc/q: cancel", format_kas(amount), format_kas(fee), format_kas(amount.checked_add(fee).ok_or_else(|| io::Error::other("send total exceeds supported amount"))?)), None, None)?;
        match terminal.prompt_key(std::time::Duration::from_millis(100))? {
            Some(PromptKey::Enter) => return Ok(true),
            Some(PromptKey::Back | PromptKey::Exit | PromptKey::Character('q' | 'Q')) => return Ok(false),
            _ => {}
        }
    }
}
fn wallet_paths(root: &Path, name: &str) -> io::Result<Vec<PathBuf>> {
    if name.is_empty() || !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_') {
        return Err(io::Error::other("Use letters, numbers, - or _ for the wallet name, or pass --wallet FILE."));
    }
    let mut paths = Vec::new();
    for folder in [super::node::wallet::shared_dir(root), root.join("wallets")] {
        let personal = folder.join(name);
        paths.extend([
            personal.join("wallet.wallet"),
            personal.join("wallet.json"),
            folder.join(format!("{name}.wallet")),
            folder.join(format!("{name}.wallet.json")),
        ]);
    }
    paths.push(root.join(format!("{name}.wallet.json")));
    Ok(paths)
}

/// Shared names take priority. A game-local wallet remains selectable by its exact path.
pub fn named_wallet(root: &Path, name: &str) -> io::Result<PathBuf> {
    let paths = wallet_paths(root, name)?;
    let (shared, local) = paths.split_at(4);
    for group in [shared, local] {
        let mut matches = group.iter().filter(|path| path.is_file());
        if let Some(path) = matches.next() {
            if matches.next().is_some() {
                return Err(io::Error::other("wallet name is ambiguous; select its exact path with --wallet FILE"));
            }
            return Ok(path.clone());
        }
    }
    Err(io::Error::other(format!("wallet '{name}' not found; use --wallet FILE or ../wallets/{name}/wallet.wallet")))
}

fn unused_wallet_path(root: &Path, name: &str) -> super::engine::Result<PathBuf> {
    let paths = wallet_paths(root, name)?;
    for candidate in &paths {
        if candidate.try_exists()? {
            return Err("A wallet with that name already exists. Choose another name.".into());
        }
    }
    Ok(paths[0].clone())
}

fn save_named_wallet(root: &Path, name: &str, password: &str, wallet: &Wallet) -> super::engine::Result<PathBuf> {
    let path = unused_wallet_path(root, name)?;
    if password.trim().is_empty() {
        wallet.save_new(&path)?;
    } else {
        wallet.save_new_encrypted(&path, password)?;
    }
    Ok(path)
}

fn wallet_password(terminal: &super::terminal::Terminal, label: &str) -> io::Result<Prompt<zeroize::Zeroizing<String>>> {
    use std::time::Duration;
    use zeroize::Zeroizing;

    terminal.begin_prompt()?;
    let mut password = Zeroizing::new(String::new());
    let mut visible = true;
    let mut redraw = true;
    let mut last_size = None;
    loop {
        let size = crossterm::terminal::size().unwrap_or((80, 24));
        if redraw || last_size != Some(size) {
            let width = usize::from(size.0.saturating_sub(1));
            let label = super::network_ui::wrap_rematch_frame(label, width);
            let frame = password_frame(&label, &password, visible, width);
            terminal.draw_private_frame(&frame, None)?;
            last_size = Some(size);
            redraw = false;
        }
        match terminal.password_input(Duration::from_millis(100))? {
            Some(PasswordInput::Key(key @ (PromptKey::Back | PromptKey::Exit | PromptKey::Enter))) => {
                terminal.draw_with_panels(label, None, None)?;
                return Ok(if key == PromptKey::Enter { Prompt::Selected(password) } else { Prompt::Back });
            }
            Some(PasswordInput::Key(PromptKey::Character(ch))) if !ch.is_control() => password.push(ch),
            Some(PasswordInput::Key(PromptKey::Backspace)) => {
                password.pop();
            }
            Some(PasswordInput::ToggleVisibility) => visible = !visible,
            _ => continue,
        }
        redraw = true;
    }
}

fn password_frame(label: &str, password: &str, visible: bool, width: usize) -> zeroize::Zeroizing<String> {
    let mut frame = zeroize::Zeroizing::new(format!("{label}\n\n"));
    let start = password.char_indices().rev().nth(width.saturating_sub(2)).map_or(0, |(index, _)| index);
    for ch in password[start..].chars() {
        frame.push(if visible { ch } else { '*' });
    }
    let toggle = if visible { "hide" } else { "show" };
    let _ = write!(frame, "▏\n\nEnter: continue · Esc: back\nF2 / Alt+H: {toggle} input");
    frame
}

pub fn open_wallet(path: &Path) -> super::engine::Result<Option<Wallet>> {
    use super::node::wallet::{Bip39AuthenticationFailed, Bip39PassphraseRequired, PasswordRequired, WalletAuthenticationFailed};

    let mut result = Wallet::load(path);
    if !interactive_tty() || result.is_ok() {
        return result.map(Some);
    }
    let terminal = super::terminal::Terminal::new()?;
    let title = format!("Unlock wallet\n{}", path.display());
    let mut password = None;
    loop {
        match result {
            Ok(wallet) => return Ok(Some(wallet)),
            Err(error) => {
                let label = if error.is::<PasswordRequired>() {
                    format!("{title}\n\nWallet file password")
                } else if error.is::<WalletAuthenticationFailed>() {
                    format!("{title}\n\n{error}. Try again.\nWallet file password")
                } else if error.is::<Bip39PassphraseRequired>() {
                    format!("{title}\n\nBIP39 passphrase")
                } else if error.is::<Bip39AuthenticationFailed>() {
                    format!("{title}\n\n{error}. Try again.\nBIP39 passphrase")
                } else {
                    return Err(error);
                };
                let Prompt::Selected(secret) = wallet_password(&terminal, &label)? else { return Ok(None) };
                result = if error.is::<Bip39PassphraseRequired>() || error.is::<Bip39AuthenticationFailed>() {
                    terminal.draw_with_panels(&title, Some("Verifying BIP39 passphrase…"), None)?;
                    Wallet::load_with_secrets(path, password.as_deref().map(String::as_str), Some(&secret))
                } else {
                    terminal.draw_with_panels(&title, Some("Verifying password…"), None)?;
                    let result = Wallet::load_with_password(path, Some(&secret));
                    password = Some(secret);
                    result
                };
            }
        }
    }
}

#[derive(Default)]
struct RecoveryDraft {
    text: zeroize::Zeroizing<String>,
    cursor: usize,
}

impl RecoveryDraft {
    fn insert(&mut self, text: &str) {
        for ch in text.chars() {
            let ch = if ch.is_whitespace() {
                ' '
            } else if ch.is_control() {
                continue;
            } else {
                ch
            };
            if self.text.len() + ch.len_utf8() > 512 {
                break;
            }
            if ch == ' ' && (self.cursor == 0 || self.text[..self.cursor].ends_with(' ') || self.text[self.cursor..].starts_with(' '))
            {
                continue;
            }
            self.text.insert(self.cursor, ch);
            self.cursor += ch.len_utf8();
        }
    }

    fn left(&mut self) {
        if let Some(ch) = self.text[..self.cursor].chars().next_back() {
            self.cursor -= ch.len_utf8();
        }
    }

    fn right(&mut self) {
        if let Some(ch) = self.text[self.cursor..].chars().next() {
            self.cursor += ch.len_utf8();
        }
    }

    fn backspace(&mut self) {
        let end = self.cursor;
        self.left();
        if self.cursor != end {
            self.text.remove(self.cursor);
        }
    }

    fn input_line(&self, width: usize, visible: bool) -> zeroize::Zeroizing<String> {
        let display = |ch| if visible || ch == ' ' { ch } else { '*' };
        let after = self.text[self.cursor..].chars().map(display).take(width / 2);
        let after_len = after.clone().count();
        let limit = width.saturating_sub(after_len + 1);
        let before = &self.text[..self.cursor];
        let start = before.char_indices().rev().nth(limit).map_or(0, |(index, ch)| index + ch.len_utf8());
        zeroize::Zeroizing::new(before[start..].chars().map(display).chain(std::iter::once('▏')).chain(after).collect())
    }

    fn invalid_word(&self, composing: bool) -> Option<usize> {
        let words = kaspa_bip32::Language::English.wordlist();
        let mut tokens = self.text.split_whitespace().enumerate().peekable();
        while let Some((index, word)) = tokens.next() {
            if index >= 24 {
                break;
            }
            // While the last word is being typed, an English word-list prefix
            // can still become valid. A separator or paste completes the word.
            let allow_prefix = composing && tokens.peek().is_none() && self.cursor == self.text.len() && !self.text.ends_with(' ');
            let matches = words.iter().any(|entry| {
                entry.eq_ignore_ascii_case(word)
                    || (allow_prefix && entry.get(..word.len()).is_some_and(|prefix| prefix.eq_ignore_ascii_case(word)))
            });
            if !matches {
                return Some(index + 1);
            }
        }
        None
    }
}

fn recovery_frame(draft: &RecoveryDraft, width: usize, visible: bool) -> zeroize::Zeroizing<String> {
    let filled = draft.text.split_whitespace().count();
    let prefix = &draft.text[..draft.cursor];
    let active = (prefix.split_whitespace().count() + usize::from(prefix.is_empty() || prefix.ends_with(' '))).clamp(1, 24);
    let columns = (width / 8).clamp(1, 8);
    let mut grid = String::new();
    for number in 1..=24 {
        let state = if number <= filled { '✓' } else { '·' };
        if number == active {
            let _ = write!(grid, "[{number:02} {state}]");
        } else {
            let _ = write!(grid, " {number:02} {state} ");
        }
        grid.push(if number % columns == 0 { '\n' } else { ' ' });
    }
    let toggle = if visible { "hide" } else { "show" };
    let header = format!(
        "IMPORT WALLET · RECOVERY WORDS\nPaste or type 24 English words in order.\nEnter the optional “25th word” (BIP39 passphrase) on the next screen.\n{filled} / 24 words filled · brackets mark your position\n{grid}",
    );
    let mut frame = zeroize::Zeroizing::new(super::network_ui::wrap_rematch_frame(&header, width));
    let input = draft.input_line(width, visible);
    frame.push('\n');
    frame.push_str(&input);
    frame.push_str(&format!(
        "\nEnter: check phrase · Esc: cancel\n←/→: move · Backspace: delete · Ctrl+U: clear\nF2 / Alt+H: {toggle} words"
    ));
    frame
}

fn recovery_words(
    terminal: &super::terminal::Terminal,
    draft: &mut RecoveryDraft,
) -> super::engine::Result<Option<kaspa_bip32::Mnemonic>> {
    use zeroize::Zeroize;
    let _paste = terminal.begin_recovery_prompt()?;
    let mut error = String::new();
    let mut visible = true;
    let mut composing = false;
    let mut redraw = true;
    let mut last_size = None;
    loop {
        let size = crossterm::terminal::size().unwrap_or((80, 24));
        if redraw || last_size != Some(size) {
            let width = usize::from(size.0.saturating_sub(1));
            let warning = if !error.is_empty() {
                Some(error.clone())
            } else if draft.text.split_whitespace().count() > 24 {
                Some("Enter the optional 25th word on the next screen.".into())
            } else {
                draft.invalid_word(composing).map(|word| format!("Word {word} is outside the English BIP39 list."))
            };
            let frame = recovery_frame(draft, width, visible);
            terminal.draw_private_frame(&frame, warning.as_deref())?;
            last_size = Some(size);
            redraw = false;
        }
        let mut input = terminal.recovery_input(std::time::Duration::from_millis(100))?.into_iter().peekable();
        while let Some(event) = input.next() {
            redraw = true;
            match event {
                RecoveryInput::Key(PromptKey::Back | PromptKey::Exit) => {
                    terminal.draw_with_panels("IMPORT WALLET", None, None)?;
                    return Ok(None);
                }
                RecoveryInput::ToggleVisibility => visible = !visible,
                RecoveryInput::Key(PromptKey::Enter) => {
                    // Some terminals paste a line break as Enter. Incomplete
                    // lines and Enter within a batch of pasted keys are separators.
                    if input.peek().is_some() {
                        draft.insert(" ");
                        composing = false;
                        continue;
                    }
                    if draft.text.split_whitespace().count() < 24 {
                        draft.insert(" ");
                    }
                    match Wallet::parse_recovery_phrase(&draft.text) {
                        Ok(mnemonic) => {
                            terminal.draw_with_panels("IMPORT WALLET", None, None)?;
                            return Ok(Some(mnemonic));
                        }
                        Err(_) if draft.text.split_whitespace().count() > 24 => {
                            error = "Enter the optional 25th word on the next screen.".into();
                        }
                        Err(reason) => error = reason.to_string(),
                    }
                }
                RecoveryInput::Key(PromptKey::Character(ch)) => {
                    draft.insert(ch.encode_utf8(&mut [0; 4]));
                    composing = !ch.is_whitespace();
                    error.clear();
                }
                RecoveryInput::Paste(text) => {
                    draft.insert(&text);
                    composing = false;
                    error.clear();
                }
                RecoveryInput::Key(PromptKey::Backspace) => {
                    draft.backspace();
                    composing = true;
                    error.clear();
                }
                RecoveryInput::Key(PromptKey::Previous) => draft.left(),
                RecoveryInput::Key(PromptKey::Next) => draft.right(),
                RecoveryInput::Clear => {
                    draft.text.zeroize();
                    draft.cursor = 0;
                    error.clear();
                }
            }
        }
    }
}

fn import_wallet(terminal: &super::terminal::Terminal, network: &str) -> super::engine::Result<Option<Wallet>> {
    let mut draft = RecoveryDraft::default();
    while let Some(mnemonic) = recovery_words(terminal, &mut draft)? {
        loop {
            let Prompt::Selected(passphrase) = wallet_password(
                terminal,
                "IMPORT WALLET · OPTIONAL 25TH WORD\n\nEnter the original BIP39 passphrase, including any spaces.\nLeave it blank if you did not set one. That is Pong’s default.\nYou will choose a wallet file password separately.",
            )?
            else {
                break;
            };
            terminal.draw_with_panels("IMPORT WALLET", Some("Deriving game address…"), None)?;
            let wallet = Wallet::import_mnemonic(mnemonic.clone(), &passphrase)?;
            let identity = super::node::wallet::public_identity(network, &wallet.player)?;
            let address = identity["address"].as_str().ok_or("wallet address unavailable")?;
            let passphrase_state = if wallet.bip39_passphrase().is_some() { "Entered" } else { "None" };
            let frame = format!(
                "IMPORT WALLET · CHECK ADDRESS\nCompare this address with the original wallet’s first receiving address.\nA different BIP39 passphrase produces a different wallet.\n\nNetwork: {network}\nBIP39 passphrase: {passphrase_state}\nGame address:\n{address}\n\nEnter: continue to wallet name · Esc: edit passphrase"
            );
            terminal.begin_prompt()?;
            loop {
                let width = crossterm::terminal::size().map(|(width, _)| usize::from(width.saturating_sub(1))).unwrap_or(79);
                terminal.draw_with_panels(&super::network_ui::wrap_rematch_frame(&frame, width), None, None)?;
                match terminal.prompt_key(std::time::Duration::from_millis(100))? {
                    Some(PromptKey::Enter) => return Ok(Some(wallet)),
                    Some(PromptKey::Back | PromptKey::Exit) => break,
                    _ => {}
                }
            }
        }
    }
    Ok(None)
}

fn import_wallet_name(terminal: &super::terminal::Terminal, root: &Path) -> super::engine::Result<Option<String>> {
    const TITLE: &str = "IMPORT WALLET · SAVE\n\nWallet name (letters, numbers, - or _)";
    let mut label = TITLE.to_owned();
    loop {
        let Prompt::Selected(name) = interactive_line_on(terminal, &label, false)? else { return Ok(None) };
        match unused_wallet_path(root, &name) {
            Ok(_) => return Ok(Some(name.to_string())),
            Err(error) => label = format!("{TITLE}\n{error}"),
        }
    }
}

fn show_created_wallet(
    path: &Path,
    network: &str,
    wallet: &super::node::wallet::Wallet,
    protected: bool,
    imported: bool,
) -> super::engine::Result<bool> {
    let identity = super::node::wallet::public_identity(network, &wallet.player)?;
    let address = identity["address"].as_str().ok_or("wallet address unavailable")?;
    let public_key = wallet.player.x_only_public_key().0;
    let backup = if wallet.bip39_passphrase().is_some() && protected {
        "Keep your wallet file password and BIP39 passphrase.\nYour recovery phrase is available in the Wallet menu."
    } else if wallet.bip39_passphrase().is_some() {
        "Back up this wallet file and keep its BIP39 passphrase.\nYour recovery phrase is available in the Wallet menu."
    } else if protected {
        "Back up this wallet file and keep its password.\nYour recovery phrase is available in the Wallet menu."
    } else {
        "Back up this wallet file. It opens without a password.\nYour recovery phrase is available in the Wallet menu."
    };
    let heading = if imported { "Wallet imported" } else { "Wallet created" };
    let body = format!(
        "{heading}\n\nNetwork: {network}\nSaved to:\n{}\n\nGame address:\n{address}\n\nPlayer public key:\n{public_key}\n\n{backup}\n\nEnter: continue to main menu · Esc: back",
        path.display()
    );
    let terminal = super::terminal::Terminal::new()?;
    terminal.begin_prompt()?;
    loop {
        let width = crossterm::terminal::size().map(|(w, _)| usize::from(w.saturating_sub(1))).unwrap_or(79).max(1);
        let frame = body
            .lines()
            .map(|line| {
                line.chars()
                    .collect::<Vec<_>>()
                    .chunks(width)
                    .map(|part| part.iter().collect::<String>())
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .collect::<Vec<_>>()
            .join("\n");
        terminal.draw_with_panels(&frame, None, None)?;
        match terminal.prompt_key(std::time::Duration::from_millis(100))? {
            Some(PromptKey::Enter) => return Ok(true),
            Some(PromptKey::Back | PromptKey::Exit) => return Ok(false),
            _ => {}
        }
    }
}

fn discover_wallets(folder: &Path) -> io::Result<Vec<PathBuf>> {
    let entries = match std::fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(vec![]),
        Err(error) => return Err(error),
    };
    let mut wallets = Vec::new();
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            wallets.extend(["wallet.wallet", "wallet.json"].map(|name| path.join(name)).into_iter().filter(|file| file.is_file()));
        } else if kind.is_file()
            && entry.file_name().to_str().is_some_and(|name| name.ends_with(".wallet") || name.ends_with(".wallet.json"))
        {
            wallets.push(path);
        }
    }
    wallets.sort();
    Ok(wallets)
}

fn choose_wallet_file(root: &Path) -> io::Result<Option<PathBuf>> {
    let folder = super::node::wallet::shared_dir(root);
    let local = root.join("wallets");
    let mut wallets = discover_wallets(&folder)?;
    if local != folder {
        wallets.extend(discover_wallets(&local)?);
    }
    if wallets.is_empty() {
        queue_choice("Open a wallet", "No wallets found in the wallets folder.", "")?;
        return Ok(None);
    }
    let terminal = super::terminal::Terminal::new()?;
    const PAGE_SIZE: usize = 6;
    let mut page = 0;
    loop {
        let start = page * PAGE_SIZE;
        let entries = &wallets[start..(start + PAGE_SIZE).min(wallets.len())];
        let mut body = String::new();
        for (index, path) in entries.iter().enumerate() {
            let name = match path.strip_prefix(&folder) {
                Ok(relative) => format!("Shared  {}", relative.display()),
                Err(_) => format!("Local   {}", path.strip_prefix(&local).unwrap_or(path).display()),
            };
            let name = name.replace(char::is_control, "?");
            writeln!(body, "  {}  {name}", index + 1).map_err(io::Error::other)?;
        }
        if page > 0 {
            body.push_str("\n  p  Previous page");
        }
        if (page + 1) * PAGE_SIZE < wallets.len() {
            body.push_str("\n  n  Next page");
        }
        match queue_choice_on(&terminal, "Open a wallet", &body, "123456pn")? {
            Some('p') => page = page.saturating_sub(1),
            Some('n') if (page + 1) * PAGE_SIZE < wallets.len() => page += 1,
            Some(key @ '1'..='6') => {
                if let Some(path) = entries.get(usize::from(key as u8 - b'1')) {
                    return Ok(Some(path.clone()));
                }
            }
            Some(_) => {}
            None => return Ok(None),
        }
    }
}

pub fn interactive_select_wallet(root: &Path, network: &str) -> super::engine::Result<Option<(PathBuf, super::node::wallet::Wallet)>> {
    let mut message = String::new();
    while let Some(choice) = {
        let terminal = super::terminal::Terminal::new()?;
        choice_on(
            &terminal,
            "Wallet",
            &format!("Network: {network}\n\n  1  Create a wallet\n  2  Open an existing wallet\n  3  Import wallet{message}"),
            "123",
            "Esc/q: quit",
        )?
    } {
        let selected = (|| -> super::engine::Result<_> {
            if choice == '1' || choice == '3' {
                let imported = choice == '3';
                let terminal = super::terminal::Terminal::new()?;
                let (name, wallet) = if imported {
                    let Some(wallet) = import_wallet(&terminal, network)? else { return Ok(None) };
                    let Some(name) = import_wallet_name(&terminal, root)? else { return Ok(None) };
                    (name, wallet)
                } else {
                    let Prompt::Selected(name) = interactive_line_on(&terminal, "New wallet name (letters, numbers, - or _)", false)?
                    else {
                        return Ok(None);
                    };
                    (name.to_string(), Wallet::generate()?)
                };
                let Prompt::Selected(password) =
                    wallet_password(&terminal, "Choose a wallet file password, or leave blank for no password")?
                else {
                    return Ok(None);
                };
                let protected = !password.trim().is_empty();
                if protected {
                    let mut label = "Confirm wallet file password";
                    loop {
                        let Prompt::Selected(confirmation) = wallet_password(&terminal, label)? else { return Ok(None) };
                        if password == confirmation {
                            break;
                        }
                        label = "Wallet passwords do not match.\nConfirm wallet password";
                    }
                }
                let title = if imported { "Import wallet" } else { "Create a wallet" };
                let status = if protected { "Encrypting and saving wallet…" } else { "Saving wallet…" };
                terminal.draw_with_panels(title, Some(status), None)?;
                let path = save_named_wallet(root, &name, &password, &wallet)?;
                drop(terminal);
                Ok(show_created_wallet(&path, network, &wallet, protected, imported)?.then_some((path, wallet)))
            } else {
                let Some(path) = choose_wallet_file(root)? else { return Ok(None) };
                Ok(open_wallet(&path)?.map(|wallet| (path, wallet)))
            }
        })();
        match selected {
            Ok(Some(wallet)) => return Ok(Some(wallet)),
            Ok(None) => message.clear(),
            Err(error) => message = format!("\n\n{}", setup_notice(&error.to_string())),
        }
    }
    Ok(None)
}
pub fn show_recovery_phrase(wallet: &super::node::wallet::Wallet) -> io::Result<()> {
    if !interactive_tty() {
        return Err(io::Error::other("Recovery phrases can only be viewed in the interactive Wallet menu."));
    }
    let Some(phrase) = wallet.recovery_phrase() else {
        let _ = queue_choice("Recovery phrase", "This older wallet uses a single signing key. Back up its wallet file.", "")?;
        return Ok(());
    };
    let terminal = super::terminal::Terminal::new()?;
    terminal.begin_prompt()?;
    loop {
        terminal.draw_with_panels(
            "Recovery phrase\n\nKeep the recovery words and any BIP39 passphrase private.\n\n  1  Reveal recovery phrase\n\nEsc/q: back",
            None,
            None,
        )?;
        match terminal.prompt_key(std::time::Duration::from_millis(100))? {
            Some(PromptKey::Character('1')) => break,
            Some(PromptKey::Back | PromptKey::Exit | PromptKey::Character('q' | 'Q')) => return Ok(()),
            _ => {}
        }
    }

    let mut frame = zeroize::Zeroizing::new(String::from("Recovery phrase\n\n"));
    for (index, word) in phrase.split_whitespace().enumerate() {
        write!(&mut *frame, "{:>2}. {word:<12}{}", index + 1, if index % 3 == 2 { "\n" } else { " " }).map_err(io::Error::other)?;
    }
    match wallet.bip39_passphrase() {
        Some(passphrase) => {
            frame.push_str("\nBIP39 passphrase (inside quotes)\n\"");
            for ch in passphrase.chars() {
                if ch.is_control() {
                    frame.extend(ch.escape_default());
                } else {
                    frame.push(ch);
                }
            }
            frame.push_str("\"\n");
        }
        None => frame.push_str("\nBIP39 passphrase: None\n"),
    }
    frame.push_str("\nEsc/q: hide");
    terminal.draw_private_frame(&frame, None)?;
    loop {
        if matches!(
            terminal.prompt_key(std::time::Duration::from_millis(100))?,
            Some(PromptKey::Back | PromptKey::Exit | PromptKey::Character('q' | 'Q'))
        ) {
            return terminal.draw_with_panels("Wallet", None, None);
        }
    }
}

pub fn action_key(key: PromptKey) -> Option<Prompt<Action>> {
    match key {
        PromptKey::Character('1') => Some(Prompt::Selected(Action::Host)),
        PromptKey::Character('2') => Some(Prompt::Selected(Action::Join)),
        PromptKey::Character('3') => Some(Prompt::Selected(Action::Configure)),
        PromptKey::Character('q' | 'Q') | PromptKey::Back => Some(Prompt::Back),
        PromptKey::Exit => Some(Prompt::Exit),
        _ => None,
    }
}
fn setup_notice(error: &str) -> String {
    // Keep long setup errors readable instead of truncating them to one row.
    let mut notice = String::from("Last attempt failed:\n");
    let mut column = 0;
    for ch in error.chars().take(360) {
        if ch == '\n' || column == 60 {
            notice.push('\n');
            column = 0;
            if ch == '\n' {
                continue;
            }
        }
        notice.push(ch);
        column += 1;
    }
    let shortened = notice.lines().take(7).collect::<Vec<_>>().join("\n");
    if shortened != notice || error.chars().count() > 360 {
        format!("{shortened}\n... Exit menu to view the full error.")
    } else {
        notice
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MenuPage {
    Main,
    Wallet,
    Settings,
    Hints(usize),
}
impl MenuPage {
    fn parent(self) -> Self {
        Self::Main
    }
}
fn main_menu_entries() -> &'static [&'static str] {
    &["Play", "Game settings", "Wallet", "Advanced settings", "Hints", "Log out"]
}

fn navigation_key(page: &mut MenuPage, key: PromptKey) -> Option<Prompt<Action>> {
    if matches!(key, PromptKey::Exit) {
        return Some(Prompt::Exit);
    }
    if matches!(key, PromptKey::Back | PromptKey::Character('q' | 'Q')) {
        if *page == MenuPage::Main {
            return Some(Prompt::Back);
        }
        *page = page.parent();
        return None;
    }
    let action = match (*page, key) {
        (MenuPage::Main, PromptKey::Character('1')) => Action::Arena,
        (MenuPage::Main, PromptKey::Character('2')) => Action::Configure,
        (MenuPage::Main, PromptKey::Character('3')) => {
            *page = MenuPage::Wallet;
            return None;
        }
        (MenuPage::Main, PromptKey::Character('4')) => {
            *page = MenuPage::Settings;
            return None;
        }
        (MenuPage::Main, PromptKey::Character('5')) => {
            *page = MenuPage::Hints(0);
            return None;
        }
        (MenuPage::Main, PromptKey::Character('6')) => Action::Logout,
        (MenuPage::Hints(index), PromptKey::Previous | PromptKey::Character('p' | 'P')) => {
            let count = super::network_ui::GAME_HINTS.len();
            *page = MenuPage::Hints((index + count - 1) % count);
            return None;
        }
        (MenuPage::Hints(index), PromptKey::Next | PromptKey::Character('n' | 'N')) => {
            *page = MenuPage::Hints((index + 1) % super::network_ui::GAME_HINTS.len());
            return None;
        }
        (MenuPage::Wallet, PromptKey::Character('1')) => Action::Send,
        (MenuPage::Wallet, PromptKey::Character('2')) => Action::Queues,
        (MenuPage::Wallet, PromptKey::Character('3')) => Action::Consolidate,
        (MenuPage::Wallet, PromptKey::Character('4')) => Action::Resume,
        (MenuPage::Wallet, PromptKey::Character('5')) => Action::ShowRecoveryPhrase,
        (MenuPage::Settings, PromptKey::Character('1')) => Action::ConfigureFee,
        (MenuPage::Settings, PromptKey::Character('2')) => Action::ConfigureAutoAccept,
        (MenuPage::Settings, PromptKey::Character('3')) => Action::ConfigurePlayback,
        (MenuPage::Settings, PromptKey::Character('4')) => Action::ConfigureBroadcast,
        (MenuPage::Settings, PromptKey::Character('5')) => Action::ConfigureReserveTarget,
        (MenuPage::Settings, PromptKey::Character('6')) => Action::ConfigureMoveBatching,
        (MenuPage::Settings, PromptKey::Character('7')) => Action::ConfigureExpiry,
        _ => return None,
    };
    Some(Prompt::Selected(action))
}
fn identity_frame(player: Option<&MenuIdentity>, details: bool) -> String {
    let Some(player) = player else {
        return String::new();
    };
    let queue_summary = super::node::queue_service::Service::wallet_summary(&player.network, &player.public_key);
    let queue_balance = queue_summary.map_or(0, |(_, balance)| balance);
    let reserved = super::node::reservations::reserved().ok();
    let (other_total, other_spendable, discovery) = match player.other_balance.lock().as_deref() {
        Ok(OtherAddressBalance::Known(balance)) => {
            (balance_amount(balance, None), reserved.as_deref().and_then(|reserved| balance_amount(balance, Some(reserved))), "")
        }
        Ok(OtherAddressBalance::NotApplicable) => (Some(0), Some(0), ""),
        Ok(OtherAddressBalance::Scanning) => (Some(0), Some(0), " · Scanning other addresses"),
        _ => (Some(0), Some(0), " · Other addresses unavailable"),
    };
    let (total, spendable, game_funds) = match player.balance.lock() {
        Ok(state) => {
            let for_unreserved = |extra| {
                reserved.as_deref().map_or_else(|| "Unavailable".into(), |reserved| balance_text(&state, Some(reserved), extra))
            };
            let total = balance_text(&state, None, other_total.and_then(|amount| queue_balance.checked_add(amount)));
            (total, for_unreserved(other_spendable), for_unreserved(Some(0)))
        }
        Err(_) => ("Unavailable".into(), "Unavailable".into(), "Unavailable".into()),
    };
    let queues = queue_summary
        .map(|(count, balance)| format!("Reusable queues: {count} sets · {} KAS\n", format_kas(balance)))
        .unwrap_or_default();
    let width = crossterm::terminal::size().map(|(w, _)| w.saturating_sub(1) as usize).unwrap_or(79).max(1);
    let address = player
        .address
        .chars()
        .collect::<Vec<_>>()
        .chunks(width)
        .map(|part| part.iter().collect::<String>())
        .collect::<Vec<_>>()
        .join("\n");
    let header = format!(
        "Wallet: {} · {}\nGame address:\n{address}\nTotal balance: {total}{discovery}\nSpendable: {spendable}\nGame funds: {game_funds}\n{queues}",
        player.wallet_name, player.network
    );
    if details {
        let other = other_total
            .filter(|&amount| amount > 0)
            .map(|amount| format!("Other receive and change addresses: {} KAS\n", format_kas(amount)))
            .unwrap_or_default();
        let queue_note = if queue_summary.is_some() { "Queue balances exclude wagers held in running games.\n" } else { "" };
        format!(
            "{header}{other}{queue_note}Spendable includes coins on discovered addresses.\nGame funds are spendable coins at your game address.\n\nPlayer public key:\n{}\n",
            player.public_key
        )
    } else {
        header
    }
}
pub fn menu_frame(player: Option<&MenuIdentity>, settings: GameSettings, _broadcast_nodes: usize) -> String {
    let mut options = String::new();
    for (index, label) in main_menu_entries().iter().enumerate() {
        let _ = writeln!(options, "  {}  {label}", index + 1);
    }
    format!(
        "PONG\n{}\n{options}  q  Quit\n\nHosting: {}\nStake: {} KAS per player + network fees\n\nNumber shortcuts available",
        identity_frame(player, false),
        settings.summary(),
        settings.stake_kas
    )
}
fn navigation_frame(page: MenuPage, player: Option<&MenuIdentity>, settings: GameSettings, broadcast_nodes: usize) -> String {
    match page {
        MenuPage::Main => menu_frame(player, settings, broadcast_nodes),
        MenuPage::Wallet => format!(
            "Wallet\n\n{}\n  1  Send KAS\n  2  Reusable queues\n  3  Consolidate available wallet coins\n  4  Game status / fee budget\n  5  Show recovery phrase\n\nNumber shortcuts · Esc/q: back",
            identity_frame(player, true)
        ),
        MenuPage::Settings => format!(
            "Advanced settings\nChanges apply immediately.\n\n  1  Game transaction fees ({})\n  2  Invitation auto-accept ({})\n  3  Playback buffering ({} DAA base)\n  4  Transaction broadcast nodes ({broadcast_nodes})\n  5  Queue reserve target\n  6  Move batching ({})\n  7  Public invitation expiry ({} s)\n\nNumber shortcuts · Esc/q: back",
            super::node::fee_policy::policy().label(),
            auto_accept_label(),
            super::network_ui::playback_base(),
            move_batch_label(),
            settings.invitation_seconds,
        ),
        MenuPage::Hints(index) => {
            let width = crossterm::terminal::size().map(|(w, _)| usize::from(w.saturating_sub(1))).unwrap_or(79);
            hint_frame(index, width)
        }
    }
}

fn hint_frame(index: usize, width: usize) -> String {
    let hints = super::network_ui::GAME_HINTS;
    let hint = &hints[index];
    let mut detail = String::new();
    let mut column = 0;
    for word in hint.detail.split_whitespace() {
        let length = word.chars().count();
        if column != 0 && column + 1 + length > width {
            detail.push('\n');
            column = 0;
        }
        if column != 0 {
            detail.push(' ');
            column += 1;
        }
        detail.push_str(word);
        column += length;
    }
    format!(
        "HINTS · {} / {}\n\n{} · {}\n\n{detail}\n\nFind it in {}\n\n↑/↓ or P/N: previous/next · Esc/q: back",
        index + 1,
        hints.len(),
        hint.section,
        hint.title,
        hint.location,
    )
}

fn move_batch_label() -> String {
    match super::network_ui::move_batch_ms() {
        0 => "one step per transaction".into(),
        ms => format!("{ms} ms"),
    }
}

fn parse_move_batch_ms(value: &str) -> Option<u64> {
    value.parse().ok().filter(|&ms| ms <= super::network_ui::MAX_MOVE_BATCH_MS)
}

pub fn move_batch_configuration() -> io::Result<Prompt<u64>> {
    let max = super::network_ui::MAX_MOVE_BATCH_MS;
    let mut hint = String::new();
    loop {
        let text = format!(
            "Move batching ({})\n\nEnter a window from 0 to {max} ms. Default: 250 ms.\nWith a nonzero window, B toggles batching for new steps. At 0 ms, batching stays off.{hint}\n\n",
            move_batch_label()
        );
        match wallet_text(&text)? {
            Prompt::Selected(value) => {
                if let Some(ms) = parse_move_batch_ms(&value) {
                    return Ok(Prompt::Selected(ms));
                }
                hint = format!("\nEnter a whole number from 0 to {max}.");
            }
            Prompt::Back => return Ok(Prompt::Back),
            Prompt::Exit => return Ok(Prompt::Exit),
        }
    }
}

fn parse_expiry(input: &str) -> Option<u16> {
    let seconds = input.trim().parse::<u16>().ok()?;
    (seconds > 0 && u64::from(seconds) * 10 <= super::node::matchmaking::MAX_OFFER_LIFETIME_DAA).then_some(seconds)
}
pub fn invitation_expiry(current: u16) -> io::Result<Prompt<u16>> {
    let max = super::node::matchmaking::MAX_OFFER_LIFETIME_DAA / 10;
    let mut hint = "";
    loop {
        let label = format!(
            "Public invitation expiry ({current} s)\n\nEnter 1 to {max} whole seconds. Default is 60.\nThe countdown starts after approval. Short invitations may expire before other clients see them.\nPrivate games are unaffected.{hint}\n\nSeconds "
        );
        match wallet_text(&label)? {
            Prompt::Selected(value) => {
                if let Some(seconds) = parse_expiry(&value) {
                    return Ok(Prompt::Selected(seconds));
                } else {
                    hint = "\nChoose a whole number within the range above."
                }
            }
            Prompt::Back => return Ok(Prompt::Back),
            Prompt::Exit => return Ok(Prompt::Exit),
        }
    }
}

fn auto_accept_label() -> String {
    match super::network_ui::auto_accept_seconds() {
        0 => "Off".into(),
        seconds => format!("{seconds}s"),
    }
}
fn parse_auto_accept_seconds(value: &str) -> Option<u64> {
    (!value.is_empty() && value.bytes().all(|b| b.is_ascii_digit())).then(|| value.parse().ok()).flatten()
}
pub fn auto_accept(input: &mut impl BufRead, out: &mut impl Write) -> io::Result<Prompt<u64>> {
    loop {
        let Some(value) = line(input, out, "Invitation auto-accept delay in whole seconds (0: never; q/Esc: back): ")? else {
            return Ok(Prompt::Back);
        };
        if let Some(seconds) = parse_auto_accept_seconds(&value) {
            return Ok(Prompt::Selected(seconds));
        }
        writeln!(out, "Enter a non-negative whole number of seconds.")?;
    }
}
pub fn interactive_auto_accept() -> io::Result<Prompt<u64>> {
    if !interactive_tty() {
        return auto_accept(&mut io::stdin().lock(), &mut io::stdout().lock());
    }
    let mut label = "Invitation auto-accept\n\nAutomatically approves joining and locks the shown stake.\nCountdown starts after submitting a game code.\nDefault: 5 seconds. 0: always require manual approval.\nEsc/q: back.\n\nEnter whole seconds:";
    loop {
        match interactive_line(label)? {
            Prompt::Selected(value) => {
                if let Some(seconds) = parse_auto_accept_seconds(&value) {
                    return Ok(Prompt::Selected(seconds));
                } else {
                    label = "Enter a non-negative whole number of seconds (0: never; q/Esc: back):";
                }
            }
            Prompt::Back => return Ok(Prompt::Back),
            Prompt::Exit => return Ok(Prompt::Exit),
        }
    }
}
fn broadcast_nodes_key(key: PromptKey) -> Option<Prompt<usize>> {
    match key {
        PromptKey::Character(ch @ '1'..='8') => Some(Prompt::Selected((ch as u8 - b'0') as usize)),
        PromptKey::Back | PromptKey::Character('q' | 'Q') => Some(Prompt::Back),
        PromptKey::Exit => Some(Prompt::Exit),
        _ => None,
    }
}
const BROADCAST_PROMPT: &str = "Transaction broadcast nodes\n\nMore nodes may improve transaction responsiveness, but use more\nCPU, memory, bandwidth and connections. Improvement is not guaranteed.\nFewer nodes use fewer resources. This adds no extra chain fees.\n\nChoose 1–8 total nodes, including the primary.\n1 uses only the primary; default: 5.\nFewer nodes may be available.\n\nq/Esc: back";
pub fn broadcast_nodes(input: &mut impl BufRead, out: &mut impl Write) -> io::Result<Prompt<usize>> {
    writeln!(out, "{BROADCAST_PROMPT}")?;
    loop {
        let Some(value) = line(input, out, "Nodes: ")? else { return Ok(Prompt::Back) };
        if value.len() == 1
            && let Some(result) = broadcast_nodes_key(PromptKey::Character(value.chars().next().unwrap()))
        {
            return Ok(result);
        }
        writeln!(out, "Choose a whole number from 1 to 8.")?;
    }
}
pub fn interactive_broadcast_nodes() -> io::Result<Prompt<usize>> {
    if !interactive_tty() {
        return broadcast_nodes(&mut io::stdin().lock(), &mut io::stdout().lock());
    }
    let terminal = super::terminal::Terminal::new()?;
    terminal.begin_prompt()?;
    let mut selection = MenuSelection::default();
    let choices = (1..=8).map(|n| format!("  {n}  {n} {}", if n == 1 { "node" } else { "nodes" })).collect::<Vec<_>>().join("\n");
    let frame = format!("{BROADCAST_PROMPT}\n\n{choices}");
    loop {
        selection.draw(&frame, "12345678", None, &terminal)?;
        if let Some(result) = terminal
            .prompt_key(std::time::Duration::from_millis(100))?
            .and_then(|key| selection.key(&frame, "12345678", key))
            .and_then(broadcast_nodes_key)
        {
            return Ok(result);
        }
    }
}
fn parse_playback_base(value: &str) -> Option<u64> {
    value.parse::<u64>().ok().filter(|value| *value <= super::network_ui::PLAYBACK_MAX_BUFFER_DAA)
}
pub fn playback_base(input: &mut impl BufRead, out: &mut impl Write) -> io::Result<Prompt<u64>> {
    loop {
        let Some(value) = line(input, out, "Display delay base (0-15 DAA; q/Esc: back): ")? else { return Ok(Prompt::Back) };
        if let Some(value) = parse_playback_base(&value) {
            return Ok(Prompt::Selected(value));
        }
        writeln!(out, "Enter a whole number from 0 to 15.")?;
    }
}
pub fn interactive_playback_base() -> io::Result<Prompt<u64>> {
    let mut label = "Playback buffering\nSmooths animation when chain updates arrive unevenly.\nLower values reduce the base delay; higher values add buffering.\nBase: 0–15 DAA (about 0–1.5 seconds on a 10-BPS network).\nAdaptive maximum: 15 DAA. Default base: 2 DAA.\n\nEnter a number, then Enter · Esc/q: back:";
    loop {
        match interactive_line(label)? {
            Prompt::Selected(value) => {
                if let Some(value) = parse_playback_base(&value) {
                    return Ok(Prompt::Selected(value));
                } else {
                    label = "Enter a whole number from 0 to 15 (q/Esc: back):";
                }
            }
            Prompt::Back => return Ok(Prompt::Back),
            Prompt::Exit => return Ok(Prompt::Exit),
        }
    }
}
fn fee_policy_frame() -> String {
    format!(
        "Game transaction fees\nHigher priority may cost more; faster acceptance is not guaranteed.\nSelected: {}\n\n  1  Priority\n  2  Normal\n  3  Economy\n\nNumber shortcuts · Esc/q: back",
        super::node::fee_policy::policy().label()
    )
}
pub fn fee_policy(input: &mut impl BufRead, out: &mut impl Write) -> io::Result<Prompt<super::node::fee_policy::FeePolicy>> {
    use super::node::fee_policy::FeePolicy;
    writeln!(out, "{}", fee_policy_frame())?;
    loop {
        let Some(value) = line(input, out, "Choose: ")? else { return Ok(Prompt::Back) };
        match value.as_str() {
            "1" => return Ok(Prompt::Selected(FeePolicy::Priority)),
            "2" => return Ok(Prompt::Selected(FeePolicy::Normal)),
            "3" => return Ok(Prompt::Selected(FeePolicy::Economy)),
            _ => writeln!(out, "Choose 1, 2, 3, or q.")?,
        }
    }
}
pub fn interactive_fee_policy() -> io::Result<Prompt<super::node::fee_policy::FeePolicy>> {
    use super::node::fee_policy::FeePolicy;
    let terminal = super::terminal::Terminal::new()?;
    terminal.begin_prompt()?;
    let frame = fee_policy_frame();
    let mut selection = MenuSelection::default();
    loop {
        selection.draw(&frame, "123", None, &terminal)?;
        match terminal.prompt_key(std::time::Duration::from_millis(100))?.and_then(|key| selection.key(&frame, "123", key)) {
            Some(PromptKey::Character('1')) => return Ok(Prompt::Selected(FeePolicy::Priority)),
            Some(PromptKey::Character('2')) => return Ok(Prompt::Selected(FeePolicy::Normal)),
            Some(PromptKey::Character('3')) => return Ok(Prompt::Selected(FeePolicy::Economy)),
            Some(PromptKey::Character('q' | 'Q') | PromptKey::Back) => return Ok(Prompt::Back),
            Some(PromptKey::Exit) => return Ok(Prompt::Exit),
            _ => {}
        }
    }
}
pub const HOST_PREPARING: &str = "HOST · Preparing your queues…\nEsc/q: return to menu.";

pub fn interactive_action(
    error: Option<&str>,
    mut warning: Option<&str>,
    player: Option<&MenuIdentity>,
    settings: GameSettings,
    broadcast_nodes: usize,
) -> io::Result<Option<Action>> {
    if !interactive_tty() {
        return action(&mut io::stdin().lock(), &mut io::stdout().lock(), settings, broadcast_nodes);
    }
    let terminal = super::terminal::Terminal::new()?;
    terminal.begin_prompt()?;
    let notice = error.map(setup_notice);
    let mut page = MenuPage::Main;
    let mut invalid = false;
    let mut selection = MenuSelection::default();
    loop {
        let frame = navigation_frame(page, player, settings, broadcast_nodes);
        let alert = if invalid { Some("Choose one of the listed options.") } else { warning.or(notice.as_deref()) };
        let keys = match page {
            MenuPage::Main => "123456q",
            MenuPage::Wallet => "12345",
            MenuPage::Settings => "1234567",
            MenuPage::Hints(_) => "",
        };
        if matches!(page, MenuPage::Hints(_)) {
            terminal.draw_with_panels(&frame, None, alert)?;
        } else {
            selection.draw(&frame, keys, alert, &terminal)?;
        }
        let timeout = std::time::Duration::from_millis(100);
        let key =
            if matches!(page, MenuPage::Hints(_)) { terminal.prompt_text_key(timeout)? } else { terminal.prompt_key(timeout)? };
        if let Some(key) = if matches!(page, MenuPage::Hints(_)) { key } else { key.and_then(|key| selection.key(&frame, keys, key)) }
        {
            warning = None;
            let previous = page;
            if let Some(choice) = navigation_key(&mut page, key) {
                match &choice {
                    Prompt::Selected(Action::Host) => terminal.draw_with_panels(&format!("PONG\n\n{HOST_PREPARING}"), None, None)?,
                    Prompt::Selected(Action::Logout) => {
                        let _ =
                            terminal.draw_with_panels("PONG\n\nLogging out…\nFinishing any pending transaction requests.", None, None);
                    }
                    Prompt::Back | Prompt::Exit => {
                        let _ =
                            terminal.draw_with_panels("PONG\n\nQuitting…\nFinishing any pending transaction requests.", None, None);
                    }
                    _ => {}
                }
                return Ok(match choice {
                    Prompt::Selected(action) => Some(action),
                    Prompt::Back | Prompt::Exit => None,
                });
            }
            invalid = page == previous;
            if page != previous && !matches!((previous, page), (MenuPage::Hints(_), MenuPage::Hints(_))) {
                selection = MenuSelection::default();
                terminal.begin_menu_page();
            }
        }
    }
}
pub fn interactive_speed() -> io::Result<Prompt<GameSpeed>> {
    if !interactive_tty() {
        return Ok(speed(&mut io::stdin().lock(), &mut io::stdout().lock())?.map(Prompt::Selected).unwrap_or(Prompt::Back));
    }
    let terminal = super::terminal::Terminal::new()?;
    terminal.begin_prompt()?;
    let mut settings = GameSettings::default();
    let mut page = ConfigurePage::Speed;
    let mut selection = MenuSelection::default();
    loop {
        let frame = configure_frame(settings, page);
        let keys = if page == ConfigurePage::Speed { "12340" } else { "123456789abcdef" };
        selection.draw(&frame, keys, None, &terminal)?;
        if let Some(key) = terminal.prompt_key(std::time::Duration::from_millis(100))?.and_then(|key| selection.key(&frame, keys, key))
        {
            let cancelled = matches!(key, PromptKey::Back | PromptKey::Character('q' | 'Q' | '\u{1b}'));
            let previous = page;
            if let Some(Prompt::Exit) = configure_prompt_key(&mut settings, &mut page, key, || terminal.begin_prompt())? {
                return Ok(Prompt::Exit);
            }
            if page != previous {
                selection = MenuSelection::default();
            }
            if page == ConfigurePage::Overview {
                return Ok(if cancelled && previous == ConfigurePage::Speed {
                    Prompt::Back
                } else {
                    Prompt::Selected(settings.speed)
                });
            }
        }
    }
}
pub fn interactive_opponent() -> io::Result<Prompt<String>> {
    if !interactive_tty() {
        return Ok(opponent(&mut io::stdin().lock(), &mut io::stdout().lock())?.map(Prompt::Selected).unwrap_or(Prompt::Exit));
    }
    loop {
        match interactive_line("Paste opponent's 64-character public key (q/Esc: main menu):")? {
            Prompt::Selected(value) if value.parse::<secp256k1::XOnlyPublicKey>().is_ok() => return Ok(Prompt::Selected(value)),
            Prompt::Selected(_) => continue,
            other => return Ok(other),
        }
    }
}
pub fn interactive_code() -> io::Result<Prompt<String>> {
    if !interactive_tty() {
        return Ok(code(&mut io::stdin().lock(), &mut io::stdout().lock())?.map(Prompt::Selected).unwrap_or(Prompt::Exit));
    }
    let terminal = super::terminal::Terminal::new()?;
    terminal.begin_prompt()?;
    let mut draft = String::new();
    let mut error = String::new();
    loop {
        let width = crossterm::terminal::size().map(|(w, _)| w.saturating_sub(1) as usize).unwrap_or(79);
        let frame = super::network_ui::wrap_rematch_frame(
            &format!("Join game\nPaste the host's complete game code.\n\nCODE: {draft}▏\n\nEnter: review game · Esc: back"),
            width,
        );
        terminal.draw_with_panels(&frame, None, if error.is_empty() { None } else { Some(error.as_str()) })?;
        match terminal.prompt_text_key(std::time::Duration::from_millis(100))? {
            Some(PromptKey::Back) => return Ok(Prompt::Back),
            Some(PromptKey::Exit) => return Ok(Prompt::Exit),
            Some(PromptKey::Enter) => {
                if draft.trim().eq_ignore_ascii_case("q") {
                    return Ok(Prompt::Back);
                }
                match super::node::invitations::parse_rendezvous_code(draft.trim()) {
                    Ok(_) => return Ok(Prompt::Selected(draft.trim().to_string())),
                    Err(reason) => error = format!("Invalid game code: {reason}. Check that you pasted the entire code."),
                }
            }
            Some(PromptKey::Backspace) => {
                draft.pop();
                error.clear();
            }
            Some(PromptKey::Character(ch)) => {
                draft.push(ch);
                error.clear();
            }
            Some(PromptKey::Previous | PromptKey::Next) | None => {}
        }
    }
}
fn interactive_line(label: &str) -> io::Result<Prompt<String>> {
    Ok(match interactive_line_with_options(label, true)? {
        Prompt::Selected(value) => Prompt::Selected(value.to_string()),
        Prompt::Back => Prompt::Back,
        Prompt::Exit => Prompt::Exit,
    })
}
fn interactive_line_with_options(label: &str, q_cancels: bool) -> io::Result<Prompt<zeroize::Zeroizing<String>>> {
    let terminal = super::terminal::Terminal::new()?;
    interactive_line_on(&terminal, label, q_cancels)
}
fn interactive_line_on(
    terminal: &super::terminal::Terminal,
    label: &str,
    q_cancels: bool,
) -> io::Result<Prompt<zeroize::Zeroizing<String>>> {
    terminal.begin_prompt()?;
    let mut draft = zeroize::Zeroizing::new(String::new());
    let prefix = if label.starts_with("GAME CODE") { "CODE: " } else { "" };
    loop {
        terminal.draw_with_panels(&format!("{label}\n{prefix}{}▏\n\nEnter: continue · Esc: back", draft.as_str()), None, None)?;
        match terminal.prompt_text_key(std::time::Duration::from_millis(100))? {
            Some(PromptKey::Back) => return Ok(Prompt::Back),
            Some(PromptKey::Exit) => return Ok(Prompt::Exit),
            Some(PromptKey::Enter) => {
                return Ok(if q_cancels && draft.trim().eq_ignore_ascii_case("q") {
                    Prompt::Back
                } else {
                    Prompt::Selected(zeroize::Zeroizing::new(draft.trim().to_string()))
                });
            }
            Some(PromptKey::Backspace) => {
                draft.pop();
            }
            Some(PromptKey::Character(ch)) => draft.push(ch),
            Some(PromptKey::Previous | PromptKey::Next) | None => {}
        }
    }
}
fn interactive_tty() -> bool {
    io::stdin().is_terminal() && io::stdout().is_terminal()
}

/// A fresh terminal reader is used only after any Setup/Frontend reader ends.
pub fn queue_choice(title: &str, body: &str, keys: &str) -> io::Result<Option<char>> {
    if !interactive_tty() {
        writeln!(io::stdout(), "{title}\n{body}")?;
        return Ok(line(&mut io::stdin().lock(), &mut io::stdout().lock(), "Choose (q: back): ")?
            .and_then(|s| s.chars().next())
            .filter(|c| keys.contains(c.to_ascii_lowercase()))
            .map(|c| c.to_ascii_lowercase()));
    }
    let terminal = super::terminal::Terminal::new()?;
    queue_choice_on(&terminal, title, body, keys)
}
pub fn queue_choice_on(terminal: &super::terminal::Terminal, title: &str, body: &str, keys: &str) -> io::Result<Option<char>> {
    choice_on(terminal, title, body, keys, "Esc/q: back")
}

fn choice_on(terminal: &super::terminal::Terminal, title: &str, body: &str, keys: &str, footer: &str) -> io::Result<Option<char>> {
    terminal.begin_prompt()?;
    let mut selection = MenuSelection::default();
    let frame = format!("{title}\n\n{body}\n\n{footer}");
    loop {
        selection.draw(&frame, keys, None, terminal)?;
        match terminal.prompt_key(std::time::Duration::from_millis(100))?.and_then(|key| selection.key(&frame, keys, key)) {
            Some(PromptKey::Back | PromptKey::Exit | PromptKey::Character('q' | 'Q')) => return Ok(None),
            Some(PromptKey::Character(c)) if keys.contains(c.to_ascii_lowercase()) => return Ok(Some(c.to_ascii_lowercase())),
            _ => {}
        }
    }
}
pub fn wallet_text(label: &str) -> io::Result<Prompt<String>> {
    if !interactive_tty() {
        return Ok(line(&mut io::stdin().lock(), &mut io::stdout().lock(), label)?.map(Prompt::Selected).unwrap_or(Prompt::Back));
    }
    interactive_line(label)
}
pub fn operation_review(title: &str, body: &str, automatic: Option<u64>) -> io::Result<bool> {
    if !interactive_tty() {
        writeln!(io::stdout(), "{title}\n{body}\nEnter a fresh blank line to approve; q/EOF cancels.")?;
        let mut answer = String::new();
        return Ok(io::stdin().read_line(&mut answer)? > 0 && answer.trim().is_empty());
    }
    let terminal = super::terminal::Terminal::new()?;
    operation_review_on(&terminal, title, body, automatic)
}
pub fn operation_review_on(terminal: &super::terminal::Terminal, title: &str, body: &str, automatic: Option<u64>) -> io::Result<bool> {
    terminal.begin_prompt()?;
    let began = std::time::Instant::now();
    let automatic = automatic.filter(|seconds| *seconds > 0);
    loop {
        let remaining = automatic.map(|seconds| seconds.saturating_sub(began.elapsed().as_secs()));
        let timer = remaining.map(|s| format!("\nAuto-approve in {s}s")).unwrap_or_else(|| "\nManual approval".into());
        terminal.draw_with_panels(
            &format!("{title}\n\n{body}\n{timer}\n\n>>> Enter: approve now <<<\nEsc / q: cancel"),
            None,
            None,
        )?;
        let approved = match terminal.prompt_key(std::time::Duration::from_millis(50))? {
            Some(PromptKey::Back | PromptKey::Exit | PromptKey::Character('q' | 'Q')) => false,
            Some(PromptKey::Enter) => true,
            _ if remaining == Some(0) => true,
            _ => continue,
        };
        let status = if approved { "Approved. Preparing submission…" } else { "Cancelled. Returning…" };
        terminal.draw_with_panels(&format!("{title}\n\n{status}"), None, None)?;
        return Ok(approved);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn play_and_settings_keep_the_same_shortcuts_on_every_network() {
        use super::*;
        assert_eq!(&main_menu_entries()[..3], ["Play", "Game settings", "Wallet"]);
        let mut page = MenuPage::Main;
        assert_eq!(navigation_key(&mut page, PromptKey::Character('1')), Some(Prompt::Selected(Action::Arena)));
        assert_eq!(navigation_key(&mut page, PromptKey::Character('2')), Some(Prompt::Selected(Action::Configure)));
    }

    #[test]
    fn public_invitation_expiry_is_in_advanced_settings() {
        use super::*;
        assert_eq!(GameSettings::default().invitation_seconds, 60);
        assert_eq!(parse_expiry("1"), Some(1));
        assert_eq!(parse_expiry("600"), Some(600));
        assert_eq!(parse_expiry("601"), None);
        assert_eq!(
            navigation_key(&mut MenuPage::Settings, PromptKey::Character('7')),
            Some(Prompt::Selected(Action::ConfigureExpiry))
        );
    }

    #[test]
    fn hints_browse_the_full_catalog_and_return_to_the_menu() {
        use super::*;
        let mut page = MenuPage::Main;
        assert_eq!(navigation_key(&mut page, PromptKey::Character('5')), None);
        for (index, hint) in super::super::network_ui::GAME_HINTS.iter().enumerate() {
            assert_eq!(page, MenuPage::Hints(index));
            assert!(navigation_frame(page, None, GameSettings::default(), 1).contains(hint.title));
            let frame = hint_frame(index, 58);
            assert!(frame.contains(hint.location));
            let screen = crate::terminal::ScreenFrame::compose(&frame, None, None, (59, 20));
            assert_eq!(screen.rows[0].style, crate::terminal::RowStyle::HintHeader);
            let section_style = match hint.section {
                "WALLET" => crate::terminal::RowStyle::Tip,
                "ADVANCED" => crate::terminal::RowStyle::PublicKey,
                _ => crate::terminal::RowStyle::Heading,
            };
            assert_eq!(screen.rows[2].style, section_style);
            assert_eq!(navigation_key(&mut page, PromptKey::Next), None);
        }
        assert_eq!(page, MenuPage::Hints(0));
        navigation_key(&mut page, PromptKey::Previous);
        assert_eq!(page, MenuPage::Hints(super::super::network_ui::GAME_HINTS.len() - 1));
        navigation_key(&mut page, PromptKey::Back);
        assert_eq!(page, MenuPage::Main);
    }

    #[test]
    fn batching_menu_accepts_milliseconds_and_zero_for_single_steps() {
        use super::*;
        let mut page = MenuPage::Settings;
        assert_eq!(navigation_key(&mut page, PromptKey::Character('6')), Some(Prompt::Selected(Action::ConfigureMoveBatching)));
        assert_eq!(parse_move_batch_ms("0"), Some(0));
        assert_eq!(parse_move_batch_ms("125"), Some(125));
        assert_eq!(parse_move_batch_ms("1000"), Some(1000));
        for invalid in ["-1", "1001", "1.5", ""] {
            assert_eq!(parse_move_batch_ms(invalid), None);
        }
    }

    #[test]
    fn wallet_import_explains_the_25th_word_and_password_visibility() {
        use super::*;
        let mut draft = RecoveryDraft::default();
        draft.insert("abandon ");
        let recovery = recovery_frame(&draft, 79, true);
        assert!(recovery.contains("“25th word” (BIP39 passphrase) on the next screen"));
        assert!(recovery.contains("01 ✓") && recovery.contains("[02 ·]"));
        assert!(recovery.contains("abandon"));
        assert!(!recovery_frame(&draft, 79, false).contains("abandon"));
        draft.insert("aba");
        assert_eq!(draft.invalid_word(true), None);
        assert_eq!(draft.invalid_word(false), Some(2));
        draft.insert("zz");
        assert_eq!(draft.invalid_word(true), Some(2));

        let sample = "caf\u{e9} word";
        let visible = password_frame("Passphrase", sample, true, 79);
        assert!(visible.contains(sample));
        assert!(visible.contains("hide input"));
        let masked = password_frame("Passphrase", sample, false, 79);
        assert!(!masked.contains(sample));
        assert!(masked.contains("*********") && masked.contains("show input"));
        let narrow = password_frame("Passphrase", sample, true, 5);
        assert!(narrow.contains("word▏"));
    }

    #[test]
    fn wallet_import_multiline_paste_can_be_corrected_without_reentry() {
        use super::*;
        let original = Wallet::generate().unwrap();
        let phrase = original.recovery_phrase().unwrap();
        let split = phrase.rfind(' ').unwrap();
        let mut draft = RecoveryDraft::default();
        draft.insert("  ");
        draft.insert(&phrase[..split].replace(' ', "\r\n"));
        draft.insert("\r\n\t");
        let before_last_word = draft.cursor;
        draft.insert("invalidword");
        let error = Wallet::parse_recovery_phrase(&draft.text).err().unwrap().to_string();
        assert!(error.contains("Word 24"));
        assert!(!error.contains("invalidword"));
        assert!(!draft.input_line(60, false).contains("invalidword"));
        while draft.cursor > before_last_word {
            draft.backspace();
        }
        draft.insert(&phrase[split + 1..]);
        let first_word = phrase.find(' ').unwrap();
        while draft.cursor > first_word {
            draft.left();
        }
        draft.left();
        draft.insert("x");
        assert!(Wallet::parse_recovery_phrase(&draft.text).is_err());
        draft.backspace();
        draft.right();
        let restored = Wallet::import_mnemonic(Wallet::parse_recovery_phrase(&draft.text).unwrap(), "").unwrap();
        assert_eq!(restored.player, original.player);
    }

    #[test]
    fn wallet_discovery_lists_supported_filenames_in_the_wallet_folder() {
        use super::*;
        let directory = tempfile::tempdir().unwrap();
        let folder = directory.path().join("wallets");
        assert!(discover_wallets(&folder).unwrap().is_empty());
        std::fs::create_dir_all(folder.join("alice")).unwrap();
        std::fs::create_dir_all(folder.join("bob")).unwrap();
        let expected = [folder.join("alice/wallet.wallet"), folder.join("bob/wallet.json"), folder.join("carol.wallet")];
        for path in &expected {
            std::fs::write(path, []).unwrap();
        }
        std::fs::write(folder.join("notes.json"), []).unwrap();
        std::fs::write(directory.path().join("outside.wallet.json"), []).unwrap();
        assert_eq!(discover_wallets(&folder).unwrap(), expected);
        assert_eq!(named_wallet(directory.path(), "carol").unwrap(), expected[2]);
    }

    #[test]
    fn wallet_names_share_one_file_and_preserve_local_fallbacks() {
        use super::*;
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("first");
        let b = dir.path().join("second");
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir_all(b.join("wallets")).unwrap();
        let local = b.join("wallets/left.wallet");
        std::fs::write(&local, []).unwrap();
        assert_eq!(named_wallet(&b, "left").unwrap(), local);
        let shared = unused_wallet_path(&a, "left").unwrap();
        std::fs::create_dir_all(shared.parent().unwrap()).unwrap();
        std::fs::write(&shared, []).unwrap();
        assert_eq!(named_wallet(&b, "left").unwrap().canonicalize().unwrap(), shared.canonicalize().unwrap());
        assert!(unused_wallet_path(&b, "left").is_err());
        std::fs::write(shared.with_extension("json"), []).unwrap();
        assert!(named_wallet(&b, "left").is_err());
    }

    #[test]
    fn blank_wallet_password_creates_a_wallet_that_opens_without_one() {
        use super::*;
        let directory = tempfile::tempdir().unwrap();
        let created = Wallet::generate().unwrap();
        let game = directory.path().join("game");
        std::fs::create_dir(&game).unwrap();
        let path = save_named_wallet(&game, "no-password", "", &created).unwrap();
        let reopened = open_wallet(&path).unwrap().unwrap();
        assert_eq!(created.player.x_only_public_key(), reopened.player.x_only_public_key());
    }

    #[test]
    fn wallet_creation_uses_the_named_path_and_protects_existing_wallets() {
        use super::*;
        use crate::node::wallet::{Wallet, WalletAuthenticationFailed};

        let directory = tempfile::tempdir().unwrap();
        let game = directory.path().join("game");
        std::fs::create_dir(&game).unwrap();
        let root = game.as_path();
        let password = "a memorable test password";
        let wallet = Wallet::generate().unwrap();
        let path = save_named_wallet(root, "player-1", password, &wallet).unwrap();
        assert_eq!(path, root.join("../wallets/player-1/wallet.wallet"));
        let player = wallet.player.x_only_public_key().0;
        assert!(Wallet::load(&path).err().unwrap().is::<crate::node::wallet::PasswordRequired>());
        assert!(save_named_wallet(root, "player-1", password, &wallet).is_err());
        assert_eq!(
            Wallet::load_with_password(&named_wallet(root, "player-1").unwrap(), Some(password)).unwrap().player.x_only_public_key().0,
            player
        );
        assert!(Wallet::load_with_password(&path, Some("wrong password")).err().unwrap().is::<WalletAuthenticationFailed>());
        let mut encrypted = std::fs::read(&path).unwrap();
        assert!(
            !encrypted
                .windows(wallet.recovery_phrase().unwrap().len())
                .any(|bytes| bytes == wallet.recovery_phrase().unwrap().as_bytes())
        );
        encrypted.truncate(10);
        std::fs::write(&path, encrypted).unwrap();
        assert!(Wallet::load_with_password(&path, Some(password)).is_err());
        std::fs::write(root.join("legacy.wallet.json"), "existing wallet").unwrap();
        assert!(save_named_wallet(root, "legacy", password, &wallet).is_err());
        assert!(save_named_wallet(root, "../outside", password, &wallet).is_err());
    }

    use super::{GameSettings, GameSpeed};

    #[test]
    fn wager_menu_accepts_whole_kas_boundaries_and_cancel_keeps_previous_stake() {
        use super::*;
        for stake in 5..=254 {
            let mut settings = GameSettings::default();
            let input = format!("4\n{stake}\nq\n");
            assert_eq!(configure(&mut io::Cursor::new(input), &mut Vec::new(), &mut settings).unwrap(), Prompt::Back);
            assert_eq!(settings.stake_kas, stake);
            assert_eq!(settings.terms().stake_kas, stake);
            settings.validate().unwrap();
        }
        for value in ["", "0", "4", "255", "256", "6.5", "-6", "+6"] {
            assert_eq!(parse_wager(value), None);
        }
        let mut settings = GameSettings { stake_kas: 127, ..Default::default() };
        configure(&mut io::Cursor::new("4\nq\nq\n"), &mut Vec::new(), &mut settings).unwrap();
        assert_eq!(settings.stake_kas, 127);
        configure(&mut io::Cursor::new("4\n255\n6.5\n254\nq\n"), &mut Vec::new(), &mut settings).unwrap();
        assert_eq!(settings.stake_kas, 254);
        assert!(menu_frame(None, settings, 8).contains("Stake: 254 KAS per player"));
        for stake_kas in [0, 4, 255] {
            assert!(GameSettings { stake_kas, ..settings }.validate().is_err());
        }
    }

    #[test]
    fn grouped_navigation_returns_to_parent_and_preserves_actions() {
        use super::*;
        for (input, expected) in [
            ("3\n1\n", Action::Send),
            ("3\n2\n", Action::Queues),
            ("3\n3\n", Action::Consolidate),
            ("3\n4\n", Action::Resume),
            ("4\n1\n", Action::ConfigureFee),
            ("4\n2\n", Action::ConfigureAutoAccept),
            ("4\n5\n", Action::ConfigureReserveTarget),
            ("4\n3\n", Action::ConfigurePlayback),
            ("4\n4\n", Action::ConfigureBroadcast),
            ("4\nq\n1\n", Action::Arena),
        ] {
            assert_eq!(action(&mut io::Cursor::new(input), &mut Vec::new(), GameSettings::default(), 8).unwrap(), Some(expected));
        }
        let mut output = Vec::new();
        assert_eq!(action(&mut io::Cursor::new("9\n4\nq\nq\n"), &mut output, GameSettings::default(), 8).unwrap(), None);
        assert!(String::from_utf8(output).unwrap().contains("Choose one of the listed options."));
        let mut page = MenuPage::Main;
        navigation_key(&mut page, PromptKey::Character('4'));
        assert_eq!(page, MenuPage::Settings);
        navigation_key(&mut page, PromptKey::Back);
        assert_eq!(page, MenuPage::Main);
        assert_eq!(navigation_key(&mut page, PromptKey::Character('6')), Some(Prompt::Selected(Action::Logout)));
        assert!(navigation_frame(page, None, GameSettings::default(), 1).contains("  6  Log out\n  q  Quit"));
        assert!(!navigation_frame(MenuPage::Wallet, None, GameSettings::default(), 1).contains("Log out"));
    }

    #[test]
    fn settings_default_auto_scores_and_explicit_terms() {
        let defaults = GameSettings::default();
        assert_eq!(
            defaults,
            GameSettings {
                speed: GameSpeed::Fast,
                ball_count: 3,
                goal_limit: 0,
                stake_kas: 5,
                big_scores: true,
                invitation_seconds: 60
            }
        );
        for (balls, goals) in [(1, 3), (2, 5), (3, 6), (4, 7), (5, 8), (6, 9), (7, 10), (8, 11)] {
            let mut settings = GameSettings { ball_count: balls, ..defaults };
            assert!(settings.validate().is_ok());
            assert_eq!(settings.win_score(), goals);
            assert_eq!(
                settings.terms(),
                crate::node::invitations::GameTerms { speed: GameSpeed::Fast, ball_count: balls, win_score: goals, stake_kas: 5 }
            );
            for explicit in 1..=15 {
                settings.goal_limit = explicit;
                assert!(settings.validate().is_ok());
                assert_eq!(settings.win_score(), explicit);
                assert_eq!(settings.terms().win_score, explicit);
            }
        }
        for balls in [0, 9, u8::MAX] {
            assert!(GameSettings { ball_count: balls, ..defaults }.validate().is_err());
        }
        for goals in [16, u8::MAX] {
            assert!(GameSettings { goal_limit: goals, ..defaults }.validate().is_err());
        }
    }

    #[test]
    fn redirected_configure_updates_settings_and_keeps_explicit_goals() {
        use super::*;
        let mut settings = GameSettings::default();
        let mut output = Vec::new();
        // Super Fast, 3 balls, explicit 9 goals, then 2 balls and back.
        let mut input = std::io::Cursor::new(b"1\n1\n2\n3\n3\n9\n2\n2\nq\n");
        assert_eq!(configure(&mut input, &mut output, &mut settings).unwrap(), Prompt::Back);
        assert_eq!(
            settings,
            GameSettings {
                speed: GameSpeed::SuperFast,
                ball_count: 2,
                goal_limit: 9,
                stake_kas: 5,
                big_scores: true,
                invitation_seconds: 60
            }
        );
        assert_eq!(settings.win_score(), 9);
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("First to 6 goals · Auto"));
        assert!(output.contains("First to win (First to 9 goals)"));
        assert!(menu_frame(None, settings, 8).contains("Hosting: Super Fast, 2 balls, First to 9 goals"));
        let mut input = std::io::Cursor::new(b"3\n0\nq\n");
        assert_eq!(configure(&mut input, &mut Vec::new(), &mut settings).unwrap(), Prompt::Back);
        assert_eq!(settings.win_score(), 5);
        assert_eq!(settings.goal_limit, 0);
    }

    #[test]
    fn big_scores_toggle_is_local_to_the_display() {
        use super::*;
        let mut settings = GameSettings::default();
        let rules = settings.terms();
        let mut output = Vec::new();
        configure(&mut io::Cursor::new("5\nq\n"), &mut output, &mut settings).unwrap();
        assert!(!settings.big_scores);
        assert!(String::from_utf8(output).unwrap().contains("5  Big scores (Off)"));
        assert_eq!(settings.terms(), rules);

        let mut page = ConfigurePage::Overview;
        assert_eq!(configure_key(&mut settings, &mut page, PromptKey::Character('5')), None);
        assert!(settings.big_scores);
        assert_eq!(page, ConfigurePage::Overview);
    }

    #[test]
    fn configure_navigation_uses_immediate_keys_and_preserves_on_cancel() {
        use super::*;
        let mut settings = GameSettings::default();
        let mut page = ConfigurePage::Overview;
        for key in ['1', 'q', '2', '\u{1b}', '3', 'Q'] {
            assert_eq!(configure_key(&mut settings, &mut page, PromptKey::Character(key)), None);
        }
        assert_eq!(page, ConfigurePage::Overview);
        assert_eq!(settings, GameSettings::default());
        assert_eq!(configure_key(&mut settings, &mut page, PromptKey::Back), Some(Prompt::Back));
        for selected in
            [ConfigurePage::Overview, ConfigurePage::Speed, ConfigurePage::ManualSpeed, ConfigurePage::Balls, ConfigurePage::Goals]
        {
            page = selected;
            assert_eq!(configure_key(&mut settings, &mut page, PromptKey::Exit), Some(Prompt::Exit));
        }
    }

    #[test]
    fn configure_page_changes_block_held_keys_without_release_events() {
        use super::*;
        use crate::terminal::PromptKeyFilter;
        use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
        use std::time::{Duration, Instant};
        for (choice, expected) in [('1', ConfigurePage::Speed), ('2', ConfigurePage::Balls), ('3', ConfigurePage::Goals)] {
            let mut filter = PromptKeyFilter::new(false);
            filter.begin_screen();
            let now = Instant::now();
            let event = KeyEvent::new_with_kind(KeyCode::Char(choice), KeyModifiers::NONE, KeyEventKind::Press);
            let mut settings = GameSettings::default();
            let mut page = ConfigurePage::Overview;
            let key = filter.filter(event, now, false).unwrap();
            configure_prompt_key(&mut settings, &mut page, key, || {
                filter.begin_screen();
                Ok(())
            })
            .unwrap();
            assert_eq!(page, expected);
            assert_eq!(filter.filter(event, now + Duration::from_millis(50), false), None);
            assert_eq!(settings, GameSettings::default(), "a held menu key must not select a value");
            let key = filter.filter(event, now + Duration::from_millis(850), false).unwrap();
            configure_prompt_key(&mut settings, &mut page, key, || {
                filter.begin_screen();
                Ok(())
            })
            .unwrap();
            assert_eq!(page, ConfigurePage::Overview);
            assert_eq!(filter.filter(event, now + Duration::from_millis(900), false), None);
        }
    }
    #[test]
    fn manual_speed_and_goals_accept_single_hex_keys_and_eight_balls() {
        use super::*;
        for ticks in 1..=15 {
            for ch in [char::from_digit(ticks, 16).unwrap(), char::from_digit(ticks, 16).unwrap().to_ascii_uppercase()] {
                let mut settings = GameSettings::default();
                let mut page = ConfigurePage::Overview;
                for key in ['1', '0', ch] {
                    configure_key(&mut settings, &mut page, PromptKey::Character(key));
                }
                assert_eq!(page, ConfigurePage::Overview);
                assert_eq!(settings.speed.tick_daa(), i64::from(ticks));
                for balls in 1..=8 {
                    settings.ball_count = balls;
                    for goals in 1..=15 {
                        settings.goal_limit = goals;
                        assert!(settings.validate().is_ok());
                        assert!(settings.terms().validate().is_ok());
                    }
                }
                page = ConfigurePage::Goals;
                configure_key(&mut settings, &mut page, PromptKey::Character(ch));
                assert_eq!(settings.goal_limit, ticks as u8);
                assert_eq!(page, ConfigurePage::Overview);
                let mut input = std::io::Cursor::new(format!("0\n{ch}\n"));
                assert_eq!(speed(&mut input, &mut Vec::new()).unwrap().unwrap().tick_daa(), i64::from(ticks));
            }
        }
        for balls in 1..=8 {
            let mut settings = GameSettings::default();
            let mut page = ConfigurePage::Balls;
            configure_key(&mut settings, &mut page, PromptKey::Character(char::from(b'0' + balls)));
            assert_eq!(settings.ball_count, balls);
            assert_eq!(page, ConfigurePage::Overview);
        }
        for ticks in [0, 16, u8::MAX] {
            assert!(GameSettings { speed: GameSpeed::Manual(ticks), ..Default::default() }.validate().is_err());
        }
    }

    #[test]
    fn configure_hints_show_decimal_choices_and_keep_extra_ball_keys_hidden() {
        use super::*;
        let settings = GameSettings::default();
        for page in [ConfigurePage::ManualSpeed, ConfigurePage::Goals] {
            let frame = configure_frame(settings, page);
            for visible in 1..=9 {
                assert!(frame.contains(&format!("\n  {visible}  ")), "{frame}");
            }
            for hidden in ["1–F", "A–F", "1–15", "hex"] {
                assert!(!frame.contains(hidden), "{frame}");
            }
        }
        assert!(configure_frame(settings, ConfigurePage::Goals).contains("  0  Auto"));
        assert!(configure_frame(settings, ConfigurePage::Speed).contains("  0  Manual configure"));
        assert!(configure_frame(settings, ConfigurePage::ManualSpeed).contains("Presets range from 5 to 8 DAA per ball step."));
        for balls in 1..=8 {
            let frame = configure_frame(GameSettings { ball_count: balls, ..settings }, ConfigurePage::Balls);
            for listed in 1..=6 {
                assert!(frame.contains(&format!("\n  {listed}  ")));
            }
            for hidden in [7, 8] {
                assert!(!frame.contains(&format!("\n  {hidden}  ")));
            }
        }
        for balls in [7, 8] {
            let mut selected = settings;
            let mut input = std::io::Cursor::new(format!("2\n{balls}\nq\n"));
            assert_eq!(configure(&mut input, &mut Vec::new(), &mut selected).unwrap(), Prompt::Back);
            assert_eq!(selected.ball_count, balls);
            assert!(selected.validate().is_ok());
        }
    }

    #[test]
    fn manual_speed_rejects_invalid_input_and_cancel_preserves_settings() {
        use super::*;
        for cancel in [PromptKey::Back, PromptKey::Character('q'), PromptKey::Character('Q'), PromptKey::Character('\u{1b}')] {
            let mut settings = GameSettings::default();
            let mut page = ConfigurePage::ManualSpeed;
            for key in [
                PromptKey::Character('0'),
                PromptKey::Character('g'),
                PromptKey::Character('G'),
                PromptKey::Enter,
                PromptKey::Backspace,
            ] {
                assert_eq!(configure_key(&mut settings, &mut page, key), None);
                assert_eq!(page, ConfigurePage::ManualSpeed);
                assert_eq!(settings, GameSettings::default());
            }
            assert_eq!(configure_key(&mut settings, &mut page, cancel), None);
            assert_eq!(page, ConfigurePage::Speed);
            assert_eq!(settings, GameSettings::default());
        }
        let mut settings = GameSettings::default();
        let mut input = std::io::Cursor::new("1\n0\n0\ng\n10\n-1\nf\n3\nF\n2\n6\nq\n");
        assert_eq!(configure(&mut input, &mut Vec::new(), &mut settings).unwrap(), Prompt::Back);
        assert_eq!(settings.speed.tick_daa(), 15);
        assert_eq!((settings.ball_count, settings.goal_limit), (6, 15));
        for answer in ["0\nq\nq\n", "0\n\u{1b}\nq\n", "0\n", "0\ng\n10\n"] {
            assert_eq!(speed(&mut std::io::Cursor::new(answer), &mut Vec::new()).unwrap(), None);
        }
        assert_eq!(speed(&mut std::io::Cursor::new("0\nq\n2\n"), &mut Vec::new()).unwrap(), Some(GameSpeed::Fast));
        let mut settings = GameSettings { goal_limit: 15, ..Default::default() };
        let mut page = ConfigurePage::Goals;
        for key in ['g', 'G', '-', ' '] {
            configure_key(&mut settings, &mut page, PromptKey::Character(key));
            assert_eq!(page, ConfigurePage::Goals);
            assert_eq!(settings.goal_limit, 15);
        }
        configure_key(&mut settings, &mut page, PromptKey::Character('0'));
        assert_eq!(settings.goal_limit, 0);
        assert_eq!(settings.win_score(), 6);
        let mut input = std::io::Cursor::new("1\n0\nq\nq\nq\n");
        let mut settings = GameSettings::default();
        assert_eq!(configure(&mut input, &mut Vec::new(), &mut settings).unwrap(), Prompt::Back);
        assert_eq!(settings, GameSettings::default());
    }

    #[test]
    fn auto_accept_menu_accepts_whole_seconds_and_cancellation() {
        use super::*;
        let mut page = MenuPage::Settings;
        assert_eq!(navigation_key(&mut page, PromptKey::Character('2')), Some(Prompt::Selected(Action::ConfigureAutoAccept)));
        for value in ["0", "1", "30", "18446744073709551615"] {
            assert_eq!(parse_auto_accept_seconds(value), value.parse().ok());
        }
        for value in ["", "-1", "1.5", "+1", "18446744073709551616"] {
            assert_eq!(parse_auto_accept_seconds(value), None);
        }
        assert_eq!(auto_accept(&mut io::Cursor::new("1.5\n-1\n3\n"), &mut Vec::new()).unwrap(), Prompt::Selected(3));
        assert_eq!(auto_accept(&mut io::Cursor::new("0\n"), &mut Vec::new()).unwrap(), Prompt::Selected(0));
        for value in ["q\n", "\x1b\n", ""] {
            assert_eq!(auto_accept(&mut io::Cursor::new(value), &mut Vec::new()).unwrap(), Prompt::Back);
        }
        assert_eq!(
            action(&mut io::Cursor::new("4\n2\n"), &mut Vec::new(), GameSettings::default(), 8).unwrap(),
            Some(Action::ConfigureAutoAccept)
        );
    }

    #[test]
    fn broadcast_menu_selects_limits_and_cancel_does_not_select() {
        use super::*;
        let mut page = MenuPage::Settings;
        assert_eq!(navigation_key(&mut page, PromptKey::Character('4')), Some(Prompt::Selected(Action::ConfigureBroadcast)));
        assert!(navigation_frame(MenuPage::Settings, None, GameSettings::default(), 3).contains("4  Transaction broadcast nodes (3)"));
        for n in 1..=8 {
            assert_eq!(broadcast_nodes_key(PromptKey::Character(char::from(b'0' + n))), Some(Prompt::Selected(n as usize)));
            assert_eq!(
                broadcast_nodes(&mut io::Cursor::new(format!("{n}\n")), &mut Vec::new()).unwrap(),
                Prompt::Selected(n as usize)
            );
        }
        assert_eq!(broadcast_nodes_key(PromptKey::Character('0')), None);
        assert_eq!(broadcast_nodes_key(PromptKey::Character('9')), None);
        for value in ["q\n", "\x1b\n", ""] {
            assert_eq!(broadcast_nodes(&mut io::Cursor::new(value), &mut Vec::new()).unwrap(), Prompt::Back);
        }
        assert_eq!(broadcast_nodes_key(PromptKey::Exit), Some(Prompt::Exit));
        assert_eq!(broadcast_nodes(&mut io::Cursor::new("0\n9\n1.5\n2\n"), &mut Vec::new()).unwrap(), Prompt::Selected(2));
        assert_eq!(
            action(&mut io::Cursor::new("4\n4\n"), &mut Vec::new(), GameSettings::default(), 8).unwrap(),
            Some(Action::ConfigureBroadcast)
        );
    }

    #[test]
    fn playback_delay_accepts_only_zero_through_fifteen() {
        use super::*;
        assert_eq!(parse_playback_base("0"), Some(0));
        assert_eq!(parse_playback_base("15"), Some(15));
        assert_eq!(parse_playback_base("16"), None);
        assert_eq!(parse_playback_base("-1"), None);
        assert_eq!(playback_base(&mut std::io::Cursor::new(b"16\n3\n"), &mut Vec::new()).unwrap(), Prompt::Selected(3));
        assert_eq!(playback_base(&mut std::io::Cursor::new(b"q\n"), &mut Vec::new()).unwrap(), Prompt::Back);
    }

    #[test]
    fn send_menu_validates_whole_kas_and_cancellation() {
        use super::*;
        let mut page = MenuPage::Wallet;
        assert_eq!(navigation_key(&mut page, PromptKey::Character('1')), Some(Prompt::Selected(Action::Send)));
        assert!(navigation_frame(MenuPage::Wallet, None, GameSettings::default(), 8).contains("1  Send KAS"));
        let mut output = Vec::new();
        assert_eq!(
            send_amount(&mut std::io::Cursor::new(b"0\n0.000000001\n184467440738\n1.5\n"), &mut output).unwrap(),
            Prompt::Selected(Some(150_000_000))
        );
        assert_eq!(send_amount(&mut std::io::Cursor::new(b"all\n"), &mut output).unwrap(), Prompt::Selected(None));
        assert_eq!(send_amount(&mut std::io::Cursor::new(b"\x1b\n"), &mut output).unwrap(), Prompt::Back);
        assert_eq!(parse_send_amount(".00000001"), Some(Some(1)));
        assert_eq!(parse_send_amount("1."), Some(Some(100_000_000)));
        assert_eq!(parse_send_amount("1.2.3"), None);
        assert_eq!(send_address(&mut std::io::Cursor::new(b"\x1b\n"), &mut output).unwrap(), None);
        let address = "kaspa:qp57jvcv65ee3m5kujq4k2kuf5wduy2ksnd4q7w3l7a25vzu03wxge7h5slp0";
        assert_eq!(
            send_address(&mut std::io::Cursor::new(format!("bad\n{address}\n")), &mut output).unwrap(),
            Some(address.to_string())
        );
    }

    #[test]
    fn wallet_details_show_complete_address_and_main_menu_stays_compact() {
        let address = "kaspa:qp57jvcv65ee3m5kujq4k2kuf5wduy2ksnd4q7w3l7a25vzu03wxge7h5slp0";
        let player = super::MenuIdentity {
            wallet_name: "alice".into(),
            public_key: "public-key".into(),
            address: address.into(),
            network: "mainnet".into(),
            balance: std::sync::Arc::new(std::sync::Mutex::new(super::Balance::Loading)),
            other_balance: std::sync::Arc::new(std::sync::Mutex::new(super::OtherAddressBalance::NotApplicable)),
        };
        let main = super::menu_frame(Some(&player), GameSettings::default(), 8);
        assert!(main.contains("Wallet: alice · mainnet"));
        assert!(main.contains("Total balance: Loading..."));
        assert!(main.contains(address) && !main.contains("public-key"));
        let frame = super::navigation_frame(super::MenuPage::Wallet, Some(&player), GameSettings::default(), 8);
        assert!(frame.contains(&format!("Game address:\n{address}")));
        assert!(frame.contains("Player public key:\npublic-key"));
        assert!(frame.contains("Total balance: Loading..."));
        assert!(frame.contains("Spendable: Loading..."));
        assert!(frame.contains("Game funds: Loading..."));
        assert!(main.contains("1  Play") && main.contains("2  Game settings"));
    }
    #[test]
    fn wallet_balances_distinguish_spendable_coins_from_game_funds() {
        use kaspa_consensus_core::{
            Hash,
            tx::{TransactionOutpoint, UtxoEntry},
        };
        let coin = |n, amount| super::super::engine::Funding {
            outpoint: TransactionOutpoint::new(Hash::from_bytes([n; 32]), 0),
            utxo: UtxoEntry::new(amount, super::super::engine::p2pk(&[2; 32]), 1, false, None),
        };
        let first = coin(1, 200_000_000);
        let second = coin(2, 125_000_001);
        let coins = super::Balance::Coins { coins: vec![first.clone(), second], daa: Some(120), coinbase_maturity: 100 };
        assert_eq!(super::balance_text(&coins, None, Some(400_000_000)), "7.25000001 KAS");
        assert_eq!(super::balance_text(&coins, Some(&[first.outpoint]), Some(0)), "1.25000001 KAS");
        assert_eq!(super::balance_text(&super::Balance::Unavailable, None, Some(400_000_000)), "Unavailable");
        let mut immature = coin(4, 300_000_000);
        immature.utxo.is_coinbase = true;
        immature.utxo.block_daa_score = 100;
        let discovered = super::Balance::Coins { coins: vec![coin(3, 400_000_000), immature], daa: Some(120), coinbase_maturity: 100 };
        assert_eq!(super::balance_amount(&discovered, Some(&[coin(3, 0).outpoint])), Some(0));
        let player = super::MenuIdentity {
            wallet_name: "test".into(),
            public_key: "test".into(),
            address: "fixed".into(),
            network: "testnet-10".into(),
            balance: std::sync::Arc::new(std::sync::Mutex::new(coins)),
            other_balance: std::sync::Arc::new(std::sync::Mutex::new(super::OtherAddressBalance::Known(discovered))),
        };
        let frame = super::identity_frame(Some(&player), true);
        assert!(frame.contains("Total balance: 10.25000001 KAS"));
        assert!(frame.contains("Spendable: 7.25000001 KAS"));
        assert!(frame.contains("Game funds: 3.25000001 KAS"));
        let main = super::menu_frame(Some(&player), GameSettings::default(), 8);
        assert!(main.contains("Spendable: 7.25000001 KAS"));
        assert!(main.contains("Game funds: 3.25000001 KAS"));
        assert!(frame.contains("Other receive and change addresses: 7 KAS"));
    }
    #[test]
    fn fee_menu_selects_policy_and_allows_cancellation() {
        use super::*;
        use crate::node::fee_policy::FeePolicy;
        let mut page = MenuPage::Settings;
        assert_eq!(navigation_key(&mut page, PromptKey::Character('1')), Some(Prompt::Selected(Action::ConfigureFee)));
        assert_eq!(fee_policy(&mut std::io::Cursor::new(b"1\n"), &mut Vec::new()).unwrap(), Prompt::Selected(FeePolicy::Priority));
        assert_eq!(fee_policy(&mut std::io::Cursor::new(b"3\n"), &mut Vec::new()).unwrap(), Prompt::Selected(FeePolicy::Economy));
        assert_eq!(fee_policy(&mut std::io::Cursor::new(b"\x1b\n"), &mut Vec::new()).unwrap(), Prompt::Back);
    }
    #[test]
    fn send_fee_menu_accepts_exact_kas_and_reprompts_invalid_values() {
        use super::*;
        use crate::node::{fee_policy::FeePolicy, wallet::SendFee};
        let mut output = Vec::new();
        assert_eq!(
            send_fee(&mut std::io::Cursor::new(b"0\nall\n-1\n0\n0.000000001\n0.00123456\n"), &mut output).unwrap(),
            Prompt::Selected(SendFee::Manual(123_456))
        );
        assert!(String::from_utf8(output).unwrap().contains("0  Manually choose total fee"));
        assert_eq!(
            send_fee(&mut std::io::Cursor::new(b"1\n"), &mut Vec::new()).unwrap(),
            Prompt::Selected(SendFee::Estimated(FeePolicy::Priority))
        );
        assert_eq!(send_fee(&mut std::io::Cursor::new(b"0\nq\n"), &mut Vec::new()).unwrap(), Prompt::Back);
    }
}
