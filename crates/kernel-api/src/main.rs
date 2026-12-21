//! Binary entry point for the ecomrust kernel HTTP API.

#![forbid(unsafe_code)]

fn main() {
    // Stub: full server bootstrap arrives in a later phase plan.
    // Keep Tokio linked so the composition-root dependency graph is real.
    let _rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("stub runtime");
    let _ = _rt;
}
