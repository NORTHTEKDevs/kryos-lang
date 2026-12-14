//! Kryos parser - recursive descent + Pratt expression parsing.
//!
//! Transforms a token stream from `kryos-lexer` into an AST defined in `kryos-ast`.

pub mod parser;

use kryos_ast::Module;
use kryos_errors::Diagnostic;
use kryos_lexer::Token;

/// Stack reserved for one parse. The parser recurses once per nesting level
/// and allows `MAX_NESTING_DEPTH` (2048) levels; a debug build spends several
/// KB per level, so 200 nested parens overflowed a 2 MB caller thread (a test
/// thread, or an LSP worker) before the depth guard could fire. Reserving
/// address space is cheap: pages are committed only as the recursion reaches
/// them. Matches the CLI's main-thread stack.
const PARSER_STACK_BYTES: usize = 256 * 1024 * 1024;

/// Runs `f` on a thread with [`PARSER_STACK_BYTES`] of stack, so the depth a
/// program may nest does not depend on the caller's stack size. Panics if the
/// OS refuses the thread (address space exhausted): loud, not a silent stack
/// overflow.
fn on_parser_stack<R: Send>(f: impl FnOnce() -> R + Send) -> R {
    std::thread::scope(|s| {
        match std::thread::Builder::new()
            .name("kryos-parse".to_string())
            .stack_size(PARSER_STACK_BYTES)
            .spawn_scoped(s, f)
        {
            Ok(handle) => handle
                .join()
                .unwrap_or_else(|payload| std::panic::resume_unwind(payload)),
            Err(e) => panic!("kryos-parser: could not start the parse thread: {e}"),
        }
    })
}

fn parse_all(tokens: Vec<Token>) -> (Module, Vec<Diagnostic>) {
    on_parser_stack(move || {
        let mut p = parser::Parser::new(tokens);
        let module = p.parse_module();
        (module, p.into_diagnostics())
    })
}

/// Parse a token stream into a `Module` AST.
///
/// Returns `Ok(Module)` on success. On failure, returns `Err(diagnostics)`.
/// The parser performs error recovery so partial results may still be available
/// in the `Ok` path even when diagnostics were emitted (soft errors).
pub fn parse(tokens: Vec<Token>) -> Result<Module, Vec<Diagnostic>> {
    let (module, diagnostics) = parse_all(tokens);
    if diagnostics.iter().any(|d| d.is_error()) {
        Err(diagnostics)
    } else {
        Ok(module)
    }
}

/// Like `parse`, but always returns every diagnostic the parser collected --
/// errors AND warnings -- instead of silently discarding non-error
/// diagnostics on success. `parse`'s `Ok` branch drops them, which is the
/// right default for a caller that only cares about success/failure, but
/// wrong for any path that should surface a parser-level WARNING (e.g. the
/// ambiguous newline-led `||`/`|` continuation, W0001) to the user. Prefer
/// this in `kryos run`/`kryos build`/`kryos check`'s pipeline.
pub fn parse_with_diagnostics(tokens: Vec<Token>) -> (Option<Module>, Vec<Diagnostic>) {
    let (module, diagnostics) = parse_all(tokens);
    let has_error = diagnostics.iter().any(|d| d.is_error());
    (if has_error { None } else { Some(module) }, diagnostics)
}
