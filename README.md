# Kaspa Pong

Two-player terminal Pong, with wagers and payouts on Kaspa.

**Kaspa Pong is in alpha. Mainnet wagers use real KAS. Fund your game wallet with only what you plan to use.**

## Get the game

Download the archive for your platform from [GitHub Releases](https://github.com/freshair18/kaspa-pong/releases) and extract it.

**Windows.** Double-click `pong.exe` in the extracted folder to open the game menu. The release includes a prebuilt executable and needs no Rust or Cargo. Keep the other extracted files alongside it.

To pass options such as `--network testnet-10`, open a terminal in the extracted folder and run `.\pong.exe --network testnet-10`. On Linux or macOS, run `./pong` from the extracted folder.

<details>
<summary>Build from source</summary>

Install Git, Rust 1.94 or newer, and the Protocol Buffers compiler (`protoc` on your PATH). On Windows, install the Visual Studio C++ Build Tools as well.

```powershell
git clone https://github.com/freshair18/kaspa-pong.git
cd kaspa-pong/pong
cargo build --locked --release --bin pong --target-dir target
```

Stay in `pong/` and replace `.\pong.exe` in the examples with `.\target\release\pong.exe` on Windows or `./target/release/pong` on Linux or macOS.

For the covenant actors and the flow of a match, see [How Pong works on Kaspa](pong/docs/GAME-DESIGN.md).

</details>

## Play a match

The **Play** menu has the same entries and shortcuts on every network. Use **2** to create a private game and **3** to join by code. **4 My matches** shows public invitations and claims for the currently selected network.

**1 Create public invitation** first checks for an available reusable queue set. If you need to create one, the client waits for Kaspa to accept it before preparing the invitation. Set the public invitation window in **Advanced settings → 7 Public invitation expiry**. The default is 60 seconds, configurable from 1 to 600 seconds, and the countdown starts after approval.

### Mainnet

Use the same client release on both computers. Each player opens Pong and chooses **Create a wallet**. Enter a password to encrypt the wallet, or leave it blank to open it without a password.

```powershell
.\pong.exe --network mainnet
```

The creation screen shows the wallet file, network, game address, and public key before you continue. New wallets use the Rusty Kaspa wallet format. You can view the recovery phrase later under **Wallet → Show recovery phrase**. Back up the wallet file and keep its password if you set one. Send KAS to the displayed `kaspa:` address. For a first match at the defaults, budget 5 KAS for your wager, 5 KAS for the queue reserve, and extra for network fees. On later launches, choose **Open an existing wallet** to see wallets in the shared `../wallets` folder or the local `wallets` folder, or pass the wallet name directly.

Choose **Import wallet** on the startup screen and paste or type the 24 English recovery words. Enter the BIP39 passphrase (sometimes called the “25th word”) only if the original wallet uses one. Password fields are visible by default. Press **F2** or **Alt+H** to hide the input. Compare the displayed game address with the original wallet’s first receiving address before saving. Pong creates new wallets without one. The wallet file password is separate from the BIP39 passphrase, which changes the game address. You can see both the recovery words and the BIP39 passphrase under **Wallet → Show recovery phrase**.

Pong calls your fixed first receiving address the **Game address**. While the menu is open, it scans the first 128 receive and 128 change addresses in the first account. Total balance includes the confirmed funds found there. **Spendable** includes coins that can be sent from discovered addresses. **Game funds** shows the portion at the game address that can fund play. Reusable queue balances are listed separately. Use **Wallet → Consolidate available wallet coins** to move coins from other addresses to the game address.

```powershell
.\pong.exe player --network mainnet
```

1. The host chooses **1 Play → 2 Create private game** and shares the displayed game code.
2. The guest chooses **1 Play → 3 Join private game by code**, pastes the code, and presses **Enter**. Review the terms and fee. By default, the offer is approved after five seconds. Press **Enter** to approve early or **Esc** to cancel. Set **Advanced settings → Invitation auto-accept** to **0** for manual approval.
3. Move with **↑ / ↓** or **W / S**. The host plays on the right. On Windows, **M** toggles sound. **Esc** opens the leave prompt. Leaving a live match can cost you the wager.

Press **5** in the main menu to browse hints with the arrow keys. In **Advanced settings → Move batching**, enter a window from 0–1000 ms. The default is 250 ms. Zero sends one paddle step per tap and ignores held-key repeats. During a match, **B** toggles batching for new inputs.

### Game settings

The host can press **2** before hosting. The guest uses the rules in the game code.

| Setting | Choices |
| --- | --- |
| Speed | Super Fast, Fast (default), Medium, Slow, or **0** for manual speed. Choose 1–9 in manual mode, with 1 the fastest. |
| Ball count | 1–6 on the menu, 3 by default. |
| First to win | 1–9 goals, or **0 Auto** to scale with the ball count. The default match is first to 6. |
| Wager | 5–254 whole KAS per player (TKAS on testnet). The default is 5. |

## Shared wallets

Run each game from its own directory. Wallets created or imported by name live in the workspace folder under `wallets/NAME/wallet.wallet`. The games also open existing `NAME/wallet.json` files. Shared names take priority over game-local names. Use the local entry in the wallet picker or pass an exact file path with `--wallet` to select a different wallet of the same name.

Use one game at a time for a given wallet and network. Signing keys are shared across games. Game sessions and queue balances stay separate. Select the same network in each game to see the same spendable coins.

## Command line

```powershell
.\pong.exe player --network mainnet host
.\pong.exe player --network mainnet join GAME_CODE
.\pong.exe player --network mainnet address
```

Put the wallet name first and flags before the command. Use `--wallet FILE` to select an exact wallet path. The client defaults to mainnet if you omit the network flag and have no local `node.json`. Use `--config FILE` for a different node config, `--endpoint ENDPOINT` for a specific RPC node, and `probe` to check the connection. Run `--help` for the full list.

## Try Testnet-10

Both players use `--network testnet-10` in the commands above. For a separate test wallet, use `../wallets/test-player/wallet.wallet` with `keygen` and select `test-player` when launching. Fund the printed `kaspatest:` address with TKAS.

## Funds and recovery

The winner gets both wagers in **Wallet → Reusable queues**. You can withdraw from or close an idle queue set.

Keep your wallet file private and back it up along with `games/`. Pong uses the queue journal there to resume pending transactions. Open **Wallet → Game status / fee budget** to check recovery.

[Advanced guide for custom nodes, queue recovery, and consolidation](ADVANCED.md)

[ISC license](pong/LICENSE)
