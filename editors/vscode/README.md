# Noev for Visual Studio Code

Language support for [Noev](https://github.com/Aethar01/noev) (`.nv` files), backed by the compiler's built-in `noev lsp` server.

## Features

- TextMate syntax highlighting for quantum ket/bra literals, ownership modifiers (`mv`, `ref`, `mut`), reversible/circuit constructs, closures, and generics
- Live diagnostics (`N001`–`N024`), quick fixes, and shot-by-shot circuit warnings
- Hover types, `///` documentation, reversibility and circuit status
- Context-aware completions, signature help, go-to-definition, find references, rename
- Inlay hints (inferred `let` types, implicit `ref`/`mut` lends, inferred `rev`), semantic tokens, document & workspace symbols, and formatting (`noev fmt`)

## Development

```bash
cd editors/vscode
npm install
npm run compile
```

Configure `noev.serverPath` in VS Code settings if `noev` is not on your `PATH`.
