/// Check every expected detail at the call site and return the error
/// for tests comparing two compilation paths. A successful result can
/// be an opaque device handle.
#[track_caller]
pub fn expect_error<T, E: std::fmt::Display>(result: Result<T, E>, details: &[&str]) -> E {
    let Err(error) = result else {
        panic!("expected an error containing {details:?}");
    };
    let message = error.to_string();
    for &detail in details {
        assert!(
            message.contains(detail),
            "missing {detail:?} in {message:?}"
        );
    }
    error
}
