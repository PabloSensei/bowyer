<p align="center">
  <img src="assets/icon/bowyer-256.png" width="112" alt="Bowyer logo">
</p>

<h1 align="center">Bowyer</h1>

<p align="center">
  <b>One native window for every AI coding agent you run.</b><br>
  Claude Code, Codex, OpenCode, Pi, Google Antigravity and DeepSeek sessions, on this computer and over SSH, in one fast GPU-rendered app.
</p>

<p align="center">
  <a href="https://pablosensei.github.io/bowyer/"><b>Website</b></a> ·
  <a href="https://github.com/PabloSensei/bowyer/releases">Releases</a> ·
  <a href="https://github.com/PabloSensei/arro">Arro, the sibling IDE</a>
</p>

<p align="center">
  <a href="https://github.com/PabloSensei/bowyer/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/PabloSensei/bowyer?include_prereleases&label=release&color=EA580C"></a>
  <a href="https://github.com/PabloSensei/bowyer/releases"><img alt="Downloads" src="https://img.shields.io/github/downloads/PabloSensei/bowyer/total?color=EA580C"></a>
  <a href="LICENSE"><img alt="License: GPL-3.0-or-later" src="https://img.shields.io/badge/license-GPL--3.0--or--later-1F1F23"></a>
  <img alt="Platform: Windows 11, Linux x86-64, macOS" src="https://img.shields.io/badge/platform-Windows%2011%20%C2%B7%20Linux%20%C2%B7%20macOS-1F1F23">
  <a href="https://github.com/sponsors/PabloSensei"><img alt="Sponsor" src="https://img.shields.io/badge/sponsor-%E2%99%A5-EA580C"></a>
</p>

<p align="center">
  <img alt="Rust" src="https://img.shields.io/badge/Rust-000000?style=for-the-badge&logo=rust&logoColor=white">
  <img alt="GPUI" src="https://img.shields.io/badge/GPUI-GPU%20rendered-1F1F23?style=for-the-badge">
  <img alt="Claude Code" src="https://img.shields.io/badge/Claude%20Code-D97757?style=for-the-badge&logo=anthropic&logoColor=white">
  <img alt="Codex" src="https://img.shields.io/badge/Codex-1F1F23?style=for-the-badge">
  <img alt="OpenCode" src="https://img.shields.io/badge/OpenCode-1F1F23?style=for-the-badge">
  <img alt="Pi" src="https://img.shields.io/badge/Pi-1F1F23?style=for-the-badge">
  <img alt="Antigravity" src="https://img.shields.io/badge/Antigravity-1F1F23?style=for-the-badge">
  <img alt="MCP" src="https://img.shields.io/badge/MCP-server-EA580C?style=for-the-badge">
  <img alt="SQLite FTS5" src="https://img.shields.io/badge/SQLite-FTS5-003B57?style=for-the-badge&logo=sqlite&logoColor=white">
  <img alt="SSH" src="https://img.shields.io/badge/SSH-remote%20hosts-1F1F23?style=for-the-badge&logo=gnubash&logoColor=white">
</p>

<p align="center">
  <a href="https://github.com/PabloSensei/bowyer/releases/latest"><b>Download</b></a> ·
  <a href="#features">Features</a> ·
  <a href="#install">Install</a> ·
  <a href="#build-from-source">Build</a> ·
  <a href="#status">Status</a> ·
  <a href="https://github.com/PabloSensei/bowyer/issues/new">Report a bug</a>
</p>

<p align="center">
  <img src=".github/readme/hero.png" alt="Bowyer in the Light theme: the session tree shows a custom group card (Checkout v2), This computer with Claude Code, OpenCode and Codex sessions and nested sub-agents, and remote SSH hosts (dev@gpu-node and staging-eu); the conversation shows folded tool calls and a code block above a composer with its own model and effort, and the side panel shows shadowed cards for the context window, plan limits, session cost and tokens" width="100%">
</p>

## See it at work

<p align="center">
  <img src=".github/readme/mission-control.gif" alt="Mission control: a tree of over 1,000 sessions across This computer and three SSH hosts opens into a 3x3 grid of nine live Claude Code, Codex and OpenCode cards; one card asks to run rm -rf .cache/build and pulses, Allow once is clicked on the card so all nine agents run in parallel, a click on a Codex card opens its live session with context and API cost, and the grid comes back with every card in its place" width="100%">
</p>

**Mission control** (`Ctrl+Shift+M`) shows every agent at work in one grid: up to nine cards, each with its harness, machine and state, full un-truncated messages and its recent log (tool calls with a spinner, then a tick or a cross; up to 500 lines for sessions loaded from history across all readable harnesses), how full its context is, its pace in tokens a second and what its last turn cost. A card that waits for you pulses, and a permission question is answered right on the card. A click opens the session; each card keeps its place.

<p align="center">
  <img src=".github/readme/speed-and-search.gif" alt="Bowyer starts in about a third of a second with 788 sessions in the tree, opens a 400 MB Claude Code session in about a second, then Ctrl+K and the words webhook retry find seven sessions of Claude Code, Codex and OpenCode as they are typed, each with the sentence where the words matched" width="100%">
</p>

**Fast to open, quick to find.** On a Windows 11 desktop Bowyer shows a tree of almost 800 sessions in 0.4 seconds and opens a 400 MB session in about a second. `Ctrl+K` searches every conversation of every harness as you type, and each result shows the sentence where your words matched.

## Why Bowyer

- **Every agent, one place.** Claude Code, Codex, OpenCode, Pi, Google Antigravity and DeepSeek each keep their history in their own folder, format and terminal. Bowyer reads all of them and shows every session you ever ran, on this machine and on your servers, in one searchable tree.
- **Native and fast.** Rust from top to bottom and a GPU-rendered UI on GPUI. No Electron, no web view. Hundreds of sessions load in a moment, a session of hundreds of megabytes opens in about a second, and search answers as you type.
- **Watch them all at once.** Mission control lays every running agent out in a grid of live cards and lets you answer a permission question without opening the session.
- **Your files stay yours.** Bowyer only reads what the harnesses write. Folders, pins, names and notes live in Bowyer's own database; your agents keep working exactly as before, with or without the window open.
- **See what a session really costs.** The context window split by what fills it, token totals, cost at API prices, and whether the prompt cache is still warm, so you know when compacting pays off.
- **Keep going from the window.** Type a message and the harness runs the turn in the background, here or on an SSH host. Every session has its own turn, composer, model and effort, so several can run at once. The answer streams in; turns start with every permission allowed (one click switches to the harness's own settings or to accepting edits only), and questions show up as buttons, not as a terminal you have to find.
- **Know where your plan stands.** For a Claude subscription the side panel shows the five-hour and weekly limits with their reset times; for an API key, what this month cost. Each machine shows how its Claude Code is signed in, and sessions that pay by API key are marked in the tree. *History* shows the last 30 days at API prices by day, week, project and session, and how full the limits were hour by hour.

## Features

<table>
  <tr>
    <td width="50%" valign="top">
      <h3>Every session in one tree</h3>
      <ul>
        <li>Grouped by environment, harness and project, or by any one of them, plus custom named cross-harness, cross-project session groups (cards you can collapse, rename, drag into, or fill in one click from the session right-click menu), pins and four sort orders. Each machine, custom group and the pinned sessions is a card of its own, and one button opens the tree down to the session you have open.</li>
        <li>Sub-agent, worktree and <code>opencode --title</code> child sessions fold under the session that started them across harnesses, and so do sessions Claude's desktop app started separately. Long projects show the latest ten with <i>Show more</i>, and one button collapses everything.</li>
        <li>Each harness has a pixel critter of its own, so a glance tells Claude Code from Codex, OpenCode, Pi or Antigravity.</li>
        <li>Sessions running in a terminal elsewhere show <i>working</i>, <i>waiting</i> or <i>your turn</i>, background sessions mark unread when a turn finishes, and the taskbar flashes when one needs you.</li>
        <li><code>Ctrl+K</code> searches titles, prompts, folders and the whole conversation text asynchronously without blocking typing (interrupted automatically when new characters are typed); each result shows the sentence where the words matched. <code>Alt+Left</code>/<code>Alt+Right</code> walk visited sessions and <code>Ctrl+Tab</code> toggles the last two.</li>
        <li><i>Delete session</i> moves a Claude Code or Codex session into <code>~/.bowyer-trash</code> on its machine. Both side panels hide into thin stripes at the window's edges (<code>Ctrl+B</code>, <code>Ctrl+Alt+B</code>).</li>
      </ul>
    </td>
    <td width="50%" valign="top">
      <img src=".github/readme/tree.png" alt="The session tree in the Light theme: a custom Checkout v2 group card, This computer with Claude Code, OpenCode and Codex sessions and three nested sub-agent sessions, followed by SSH hosts dev@gpu-node and staging-eu">
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <img src=".github/readme/chat-light.png" alt="A conversation in the Light theme with folded thinking, a one-line summary of seven tool calls, highlighted Rust code and a follow-up turn">
    </td>
    <td width="50%" valign="top">
      <h3>A chat, not a terminal dump</h3>
      <ul>
        <li>Markdown with tables, highlighted code with Copy and Run, folded thinking, and tool calls folded into one line per run that opens into the commands, their output and the diffs.</li>
        <li>Background task notices, what a hook told the model and the summary a harness writes when it compacts the context (including Antigravity checkpoints) each shrink to one short line.</li>
        <li>Paste screenshots, drop files, <code>/</code> for commands, skills and saved prompt templates (yours, the project's and plugins', with descriptions), <code>@</code> for files of the session's folder, and Up/Down for prompt history while each session keeps its own draft. <code>Ctrl+F</code> searches inside the open conversation and highlights every match, <code>Alt+Up</code>/<code>Alt+Down</code> jump between prompts, text selection asks across messages, every turn has copy/time buttons, and named files open or reveal on right-click.</li>
        <li>The machine and a clickable project badge (copy path, open folder, start a new session here) stay at the top of the conversation, so prompts go to the right host and folder.</li>
        <li>A prompt shows the moment it is sent. When the model cannot be reached, a line over the composer says so, with the try and the wait (Claude Code and Codex); a harness that has said nothing for 30 seconds is named too, and Mission control's cards say the same.</li>
        <li>Claude Code, Codex, OpenCode and Antigravity ask before a command or an edit their settings don't allow, right in the window; questions from Claude Code, Codex and Antigravity come with their choices and a field for your own answer.</li>
        <li>Send another prompt while a turn runs and it goes next, or straight in while Claude Code waits for a command it left in the background (listed above the composer, each with its own stop).</li>
        <li><i>Branch from here</i> under a prompt of a Claude Code session starts a new session from the conversation before it. <i>Changes of this turn</i> shows what the answer did to each file, from Claude Code's own backups, and undoes the whole turn (the files as they are go to the trash first).</li>
        <li>The view stays where you read while new text arrives, with a scrollbar you can drag and a button back to the end. A prompt that never reached the model can be deleted, and Claude Code resumes from the answer before it.</li>
      </ul>
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <h3>What a session holds</h3>
      <ul>
        <li>Environment, folder, Git branch (worktrees too) and model.</li>
        <li>The context window split by what fills it; for Claude Code exactly as Claude counts it, with system prompt, tools, MCP servers, skills and messages.</li>
        <li>The plan's five-hour and weekly limits, asked from Claude Code, Codex or Antigravity's <code>agy</code> without a model call (Antigravity's per group of models), or an API account's spending this month, with 30 days of history.</li>
        <li>Antigravity sessions show their model, context and tokens too, read from the conversation's own database.</li>
        <li>Token totals and a segmented chart by input, cache write, cache read and output, cache hit rate, cost at API prices (Anthropic, DeepSeek, OpenAI and Gemini), the price of the next turn and of a compaction at the current cache state, a countdown for the prompt cache, and while it is warm, what the same would cost once it is cold.</li>
        <li>Every file the session changed as a tree, every command it ran (click a command to open its full command line and output in a wide modal with text selection, <code>Ctrl+C</code>/<code>Ctrl+A</code> and Copy buttons), and the sub-agents it started, the latest ten first.</li>
        <li>Each section lives in its own shadowed card and folds by its title; the context title keeps a small gauge of how full the window is.</li>
      </ul>
    </td>
    <td width="50%" valign="top">
      <img src=".github/readme/session.png" alt="The Session panel in the Light theme with folding sections: context 51k of 1M split into six parts, plan limits folded, session cost $0.227 with a warm prompt cache, token totals, changed files and commands" width="60%">
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <img src=".github/readme/diff.png" alt="A diff of checkout.rs from the Changes tab in the Light theme, with Stage and Discard for the hunk and Stage file for the whole file">
    </td>
    <td width="50%" valign="top">
      <h3>Files, Git and a terminal</h3>
      <ul>
        <li>A Files tab with the folder's tree and a preview of text and pictures, locally or over SSH.</li>
        <li>A Changes tab with staged and unstaged files, diffs by hunk with Stage, Unstage and Discard, commit, fetch, pull, push and branch switching.</li>
        <li>Built-in terminals (<code>Ctrl+`</code>) open as tabs under the conversation, in the session's folder, here or on the SSH host. Each session keeps its own, and on Windows the list next to <b>+</b> opens PowerShell, Command Prompt, Git Bash or WSL.</li>
        <li>Claude Code sessions here connect to the IDE that has their folder open (Arro, VS Code, JetBrains).</li>
      </ul>
    </td>
  </tr>
</table>

And more:

- **Transfer between harnesses and models.** Move any session from its header **Transfer** button, the tree menu, or `/transfer`: reuse an existing compact checkpoint, run `/compact` (or a read-only handoff summary turn) first, or build a Markdown digest locally without a model call, pick the target harness, model and effort, and start a fresh session with optional next-task instructions.
- **A branch of its own.** A new session can start in a Git worktree on a branch of its own, so the agent's edits stay apart from your checkout (type to filter and use arrows to pick a project in New session). The branch shows in the session's header with its commits and uncommitted files; one click merges it back with a merge commit or throws it away, each after a question. A conflict leaves both sides as they were.
- **SSH hosts from the window.** A window of their own lists your hosts with how each signs in and whether it can be read; a host's page shows the full error, its `~/.ssh/config` entry, the harnesses found there with their versions and sessions, and lets you check it again or remove it. Add `user@host` (or pick one of your `~/.ssh/config` hosts) with a key of its own or a password kept by the system: Windows Credential Manager, the macOS Keychain, or the Secret Service keyring on Linux (GNOME Keyring, KWallet, KeePassXC; the Linux keyring tried against a test keyring only). The connection is checked before it is saved, an unknown host key is shown by its fingerprint before you trust it, and sessions on the host appear next to local ones.
- **Memory for your agents.** `bowyer mcp` is an MCP server with one `recall` tool: an agent asks "did we solve this before?" and gets the past sessions of the project with their problem, fix, commit and ticket, then reads the parts it needs. Short digests of sessions can be written by a cheap model on request. One switch turns it off, another turns it off for a single project, and the window shows the command that connects it to Claude Code, Codex or OpenCode. Claude Code on an SSH host reaches it too, through a tunnel the window keeps open, with a token of that host's own.
- **Harness versions** next to each harness in the tree, the composer and the new-session dialog, with an arrow when a newer release is out: it runs the harness's own update in a terminal tab. A harness that is not installed shows its official install command (OpenCode 2 included); a window with no sessions yet starts with the harnesses it found and the commands for the rest.
- **Any model the harness knows.** Codex, OpenCode, Antigravity and Pi pick their model from their own list (`codex debug models`, `opencode models`, `agy models`, `pi --list-models`): type to search, narrow it to one provider, or type an id whole. Claude Code, Codex (`minimal`–`max`) and Pi also take an effort level per session.
- **MCP servers, plugins and skills** of each harness (including Codex and Antigravity) at a glance, in groups with their counts; Claude Code plugins and skills switch on and off (Bowyer keeps a backup of the settings it changes).
- **Settings in one place,** in a dialog over the window: language, appearance, sessions, prompt templates, harnesses, SSH hosts, terminal, search, memory and updates.
- **Quits cleanly.** When a turn is at work, a command an agent left in the background still runs, or a terminal runs a program, quitting asks first (showing Bowyer's renamed session titles with one-click **Open** jump buttons to each running session or busy terminal), then stops them and waits for them to end. A harness that only waits for you and a shell at its prompt are stopped without a question.
- **Stays awake while agents work.** While a turn runs, an agent's background command goes on, or a terminal is busy, the computer does not go to sleep (the screen may still turn off). One switch in the settings turns it off.
- **Themes.** Nine built in (Dark, Light, High Contrast, Retro, Nord, Mocha, Paper, the violet Nightfall and the pink-and-blue Neon Dusk), your own as JSON with a live editor, and import of VS Code themes and IntelliJ `.icls` schemes. The interface speaks English, Simplified Chinese, Spanish, Brazilian Portuguese, German, French, Japanese and Russian.
- **Stays out of the way.** Closing the window can keep Bowyer in the notification area, watching your sessions: on Windows, and on Linux desktops whose panel shows tray icons (StatusNotifierItem: KDE, GNOME with the AppIndicator extension, waybar and others).
- **Recent sessions on top.** Under the pinned ones, the sessions at work last (5 by default, or 3, 10, 20 or none in Settings), each still in its place in the tree too.
- **Keeps the prompt cache while you are away, when it pays.** Turn it on for a Claude Code session in its cost panel (or for all in Settings): it starts warming right away with a live ping countdown and pings the session shortly before the cache expires with a call that only reads the cache and stops before answering, for as long as pings cost less than coming back cold would; then it compacts the session if that pays, or lets the cache go.
- **Answer with a click.** When an answer ends with a question, buttons over the composer offer its options, or yes and no; the first shows greyed in the empty field and Tab puts it there. They come from the answer's own text, for every harness, with no extra model call.
- **Export and compact.** Export any session to Markdown from its menu or `/export` with folded tool calls, and run `/compact` in-window for Claude Code, OpenCode and Antigravity.
- **Updates itself** from a signed feed: it checks on start and twice a day, and installs only when you click.

## Install

Download the package for your system from [Releases](https://github.com/PabloSensei/bowyer/releases/latest). Every file has a `.sha256` file next to it.

Bowyer does not bundle the agents: install Claude Code, Codex, OpenCode, Pi, Antigravity's `agy` or DeepSeek Harness the usual way. Bowyer finds their history in your home folder (or on the SSH host) and calls their command line tools to run new turns.

### Windows 11 x86-64

1. Run `bowyer_<version>_x64-setup.exe`. It installs for the current user into `%LOCALAPPDATA%\Bowyer`, without administrator rights, and adds Start menu and desktop shortcuts.
2. The installer is not code-signed yet, so SmartScreen may stop it: choose **More info**, then **Run anyway**.

### Linux x86-64

The build needs glibc 2.35 or newer: Ubuntu 22.04, Debian 12, Fedora 36, openSUSE Tumbleweed, Arch Linux or a later release. Each package is installed in a clean container of its distribution before a release.

Debian, Ubuntu, Linux Mint, Pop!_OS:

```shell
sudo apt install ./bowyer_<version>_amd64.deb
```

Fedora:

```shell
sudo dnf install ./bowyer-<version>-1.x86_64.rpm
```

openSUSE Tumbleweed:

```shell
sudo zypper install --allow-unsigned-rpm ./bowyer-<version>-1.x86_64.rpm
```

Arch Linux, Manjaro, EndeavourOS:

```shell
sudo pacman -U ./bowyer-<version>-1-x86_64.pkg.tar.zst
```

Anywhere else, use the AppImage:

```shell
chmod +x bowyer_<version>_x86_64.AppImage
./bowyer_<version>_x86_64.AppImage
```

The AppImage needs `libfuse2`; the window needs `libfontconfig`, `libwayland`, `libx11`, `libxcb` and `libxkbcommon` at run time.

### macOS (Apple silicon)

1. Open `Bowyer_<version>_aarch64.dmg` and drag `Bowyer` into Applications.
2. The app is not notarized, so Gatekeeper stops the first start. Control-click `Bowyer.app`, choose **Open** and confirm, or run `xattr -dr com.apple.quarantine /Applications/Bowyer.app`.

### Updates and limitations

Bowyer checks for a new version on start and twice a day (Settings → Updates turns that off) and installs it only after you click **Install and restart**. The package is accepted only when its signature matches the key built into Bowyer. The Windows installer, the AppImage and the macOS app update themselves; a `.deb`, `.rpm` or Arch installation only tells you that a version is out.

Your library, themes and caches live in `%APPDATA%\Bowyer`, `~/.local/share/Bowyer` or `~/Library/Application Support/Bowyer` and survive uninstalling.

Known limitations:

- Linux and macOS are built and tested by CI, but used far less than the Windows build.
- Claude Code and OpenCode are used every day. Codex `app-server` handshake (`account/rateLimits/read`, `account/read`, `model/list`), `codex debug models`, skills and plugins were verified against Codex 0.177; a real Codex model turn has not been run yet. DeepSeek Harness support is written from its sources and has not been tried against a real installation.
- Typing through a Japanese, Chinese or Korean input method (IME) in the message field is new and has not been tried with a real IME yet.
- Pi and Antigravity sessions are read from real installations; turns of both from the window are new. Conversations of the Antigravity IDE can be read but not continued (only the IDE goes on with them).
- A session in a branch of its own has been tried on this computer only, not over SSH.
- The packages are not code-signed or notarized.
- The notification area icon is on Windows and Linux; macOS has none yet. On Linux it has been tried against a test panel only.

## Build from source

The Rust toolchain is pinned in [`rust-toolchain.toml`](rust-toolchain.toml). On Linux install `libfontconfig1-dev libwayland-dev libx11-dev libxcb1-dev libxkbcommon-dev libxkbcommon-x11-dev` first.

```shell
cargo run --release -p harness
cargo test --workspace --exclude ui-kit
```

The binary is `bowyer`. `--data-dir <folder>` keeps the database somewhere else, `BOWYER_LOG=info` (or `debug`) prints the log to standard error, and `bowyer mcp` runs the memory server instead of the window. Installers are built with cargo-packager; [packaging/README.md](packaging/README.md) explains how, including update signing.

## Status

| Area | State |
|---|---|
| Session tree, search, conversation view | ✅ Works every day |
| Mission control | 🚧 New |
| Claude Code: history, live turns, permissions, plugins | ✅ Works |
| OpenCode: history, live turns over the Agent Client Protocol | ✅ Works |
| Pi, Google Antigravity: history | ✅ Works |
| Pi, Google Antigravity: live turns | 🚧 New |
| Codex: history, live turns over `app-server`, limits, skills | 🚧 `app-server` & CLI catalog verified; no real turn yet |
| DeepSeek Harness | 🚧 Written, untested |
| SSH hosts: sessions, files, Git, terminal, live turns | ✅ Works |
| Git changes, built-in terminal | ✅ Works |
| Sessions in a branch of their own (Git worktree) | 🚧 New |
| Memory MCP server | 🚧 New |
| Plan limits, spending and its 30-day history | 🚧 New |
| Updates from a signed feed | 🚧 New |
| Windows 11 x86-64 | ✅ Supported |
| Linux x86-64 | 🚧 Preview release |
| macOS (Apple silicon) | 🚧 Preview release |

## Support

Bowyer is free. If it saves you time, you can support its development (mostly AI subscriptions) through [GitHub Sponsors](https://github.com/sponsors/PabloSensei).

Found a problem? [Open an issue](https://github.com/PabloSensei/bowyer/issues/new).

## Acknowledgements

Bowyer stands on the work of others: [GPUI](https://github.com/zed-industries/zed) by Zed Industries for the UI, [alacritty_terminal](https://github.com/alacritty/alacritty) for the terminal, [SQLite](https://sqlite.org) through [rusqlite](https://github.com/rusqlite/rusqlite) for the library and search, [minisign-verify](https://github.com/jedisct1/rust-minisign-verify) for update signatures, [cargo-packager](https://github.com/crabnebula-dev/cargo-packager) for the installers, [Lucide](https://lucide.dev) and the IntelliJ Platform icons for icon shapes, and the [Inter](https://rsms.me/inter/) and [JetBrains Mono](https://www.jetbrains.com/lp/mono/) fonts. Much of the window's foundation comes from [Arro](https://github.com/PabloSensei/arro).

## License

Bowyer is free software, licensed under the [GNU General Public License, version 3 or later](LICENSE) (GPL-3.0-or-later). You may use it for any purpose, including at work, study and change it, and share it, changed or not; whoever shares a changed version shares its source under the same license.

Third-party components keep their own licenses; every package carries them in its `licenses` folder, with `THIRD-PARTY.txt` listing every Rust crate in the binary. The `NOTICE-ARRO.md` files of the GPUI platform crates in [`vendor/`](vendor/) list the changes made to them.
