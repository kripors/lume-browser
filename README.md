# Lume

A light desktop browser for macOS, written in Rust, where the AI agent you already use can operate web pages for you.

![Lume with pinned tabs, a tab group, a Wikipedia page and the agent chat, where the agent opened a second page to answer a question](assets/screenshot.png)

Lume uses the WebKit engine that ships with macOS instead of bundling a browser engine, so the whole app is about 18 MB. It has no AI model of its own: you connect Claude Code, Codex, opencode, or any OpenAI-compatible API, and ask it to read pages, click, fill in forms and move between tabs.

> **Status:** early development. Lume runs on macOS only. There are no signed releases yet, so you build it from source.

## Features

- **Agent chat** beside the page. You can pause it, take over, or stop it at any time.
- **You stay in control.** The agent asks before it changes one of your tabs or downloads a file, a read-only mode blocks changes, and an activity list shows what it did.
- **Pinned tabs and tab groups**, with tabs on top or on the side. Inactive tabs go to sleep to free memory.
- **Bookmarks, history, downloads** and address bar suggestions.
- **Ad and tracker blocking** with the EasyList, EasyPrivacy and EasyList Portuguese filter lists.
- **Private windows** that leave no history on disk.
- **Bitwarden and Web PKI extensions** (needs macOS 15.4 or later).
- English and Brazilian Portuguese.

## Build and run

You need macOS and [Rust](https://rustup.rs). The right Rust version is installed on the first build.

```bash
./scripts/bundle-macos.sh
cp -R target/release/Lume.app /Applications/
```

The app is signed only for the Mac that built it.

For development:

```bash
cargo build --bins && cargo run --bin lume
cargo test
```

`cargo build --bins` matters: the browser starts two helper programs, `lume-mcp` and `lume-agent`, from its own folder.

## Connect an agent

Choose the connection in **Settings > Agent**.

| Connection | What you need |
|---|---|
| Claude Code | Node.js, and Claude Code installed and signed in |
| Codex | Node.js, and Codex installed and signed in |
| opencode | opencode installed and signed in |
| OpenAI-compatible API | An address and, if the service asks for one, a key. OpenCode Go and Ollama come filled in |

API keys are stored in the macOS Keychain. The page content the agent reads is sent to the service you connect, under that service's terms.

## How it works

| Part | Role |
|---|---|
| `lume` | The browser: windows, tabs, chat, approvals and the activity list |
| `lume-mcp` | Offers the browser actions to the agent over the [Model Context Protocol](https://modelcontextprotocol.io) |
| `lume-agent` | The agent used with an OpenAI-compatible API |

Lume talks to agents over the [Agent Client Protocol](https://agentclientprotocol.com).

## Security

Page content is untrusted and can try to mislead an agent. The approvals reduce that risk but do not remove it, so check what the agent is about to do on sites that matter to you.

## License

[Apache License 2.0](LICENSE). The license does not grant rights to the Lume name or logo.

Lume is an independent project. It is not affiliated with Anthropic, OpenAI, or the makers of the other agents and extensions it works with.
