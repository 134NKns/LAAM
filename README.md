# laam

> *ล่าม* (Thai for "interpreter")

An interpreter layer for AI coding agents that translates Thai prompts into English before they reach the LLM, cutting non-English token overhead while keeping code, paths, identifiers, and exact quoted strings untouched.

> **Status:** Early development — design and implementation in progress.

## Why

Tokenizers split Thai script into significantly more tokens than equivalent English text (roughly **2.7×** on Claude), which increases both cost and context usage across every turn of a session.

`laam` aims to solve this by sitting *in front of* the agent:

```text
Thai prompt ──► laam (protect literals & translate) ──► English prompt ──► LLM
```

## Planned Design

- **Literal preservation:** Keep code blocks, inline code, file paths, commands, URLs, numbers, and exact quoted Thai strings (such as UI labels) unchanged.
- **Pre-prompt interception:** Pair an MCP server (for explicit translation/inspection tools and configuration) with a pre-prompt hook or lightweight proxy so the LLM receives the shorter English prompt directly rather than paying tokens for both Thai input and a tool call.
- **Opt-in bypass:** Pass multi-line pasted blocks or prompts marked to stay verbatim directly through to the agent.
- **Fail-open:** If translation fails or validation catches a missing literal, forward the original Thai prompt so nothing is ever lost or blocked.

## Planned Scope

- [ ] Core Thai → English prompt translator with literal protection & validation
- [ ] Pre-prompt hook / proxy integration
- [ ] MCP server interface for manual tools & token-savings reporting
- [ ] Optional English → Thai reply translation

## License

TBD
