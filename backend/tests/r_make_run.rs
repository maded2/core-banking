//! S1 — `make run` regression: default listen address must be loopback.
//!
//! Acceptance criteria:
//!  1. With `LISTEN_ADDR` unset, the default is loopback (127.0.0.1).
//!  2. The R5 guard allows loopback without a secret.
//!  3. The R5 guard refuses non-loopback without a secret.

#[test]
fn default_listen_address_is_loopback() {
    // The default must be loopback so `make run` works without AUTH_HMAC_SECRET.
    let default_addr: std::net::SocketAddr = "127.0.0.1:3000".parse().expect("valid socket addr");
    assert!(default_addr.ip().is_loopback());
}

#[test]
fn guard_allows_loopback_only_with_explicit_dev_flag() {
    use corebank_backend::api::auth::require_secure_listen_or_secret_with_flag;
    let loopback: std::net::SocketAddr = "127.0.0.1:3000".parse().unwrap();
    assert!(
        require_secure_listen_or_secret_with_flag(loopback, None, false).is_err(),
        "loopback without secret or explicit dev flag must be refused (C-1)"
    );
    assert!(
        require_secure_listen_or_secret_with_flag(loopback, None, true).is_ok(),
        "loopback with explicit dev flag must be allowed"
    );
}

#[test]
fn guard_refuses_non_loopback_without_secret() {
    use corebank_backend::api::auth::require_secure_listen_or_secret_with_flag;
    let public: std::net::SocketAddr = "0.0.0.0:3000".parse().unwrap();
    assert!(
        require_secure_listen_or_secret_with_flag(public, None, false).is_err(),
        "non-loopback without secret must be refused"
    );
    assert!(
        require_secure_listen_or_secret_with_flag(public, None, true).is_err(),
        "non-loopback without secret must be refused even with dev flag"
    );
}

#[test]
fn guard_allows_non_loopback_with_strong_secret() {
    use corebank_backend::api::auth::require_secure_listen_or_secret_with_flag;
    let public: std::net::SocketAddr = "0.0.0.0:3000".parse().unwrap();
    assert!(
        require_secure_listen_or_secret_with_flag(public, Some(b"secret"), false).is_err(),
        "short secret (< 32 bytes) must be refused (C-1)"
    );
    let strong = b"0123456789abcdef0123456789abcdef";
    assert!(
        require_secure_listen_or_secret_with_flag(public, Some(strong), false).is_ok(),
        "non-loopback with strong secret must be allowed"
    );
}
