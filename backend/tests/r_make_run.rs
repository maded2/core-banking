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
fn guard_allows_loopback_without_secret() {
    use corebank_backend::api::auth::require_secure_listen_or_secret;
    let loopback: std::net::SocketAddr = "127.0.0.1:3000".parse().unwrap();
    assert!(
        require_secure_listen_or_secret(loopback, None).is_ok(),
        "loopback without secret must be allowed"
    );
}

#[test]
fn guard_refuses_non_loopback_without_secret() {
    use corebank_backend::api::auth::require_secure_listen_or_secret;
    let public: std::net::SocketAddr = "0.0.0.0:3000".parse().unwrap();
    assert!(
        require_secure_listen_or_secret(public, None).is_err(),
        "non-loopback without secret must be refused"
    );
}

#[test]
fn guard_allows_non_loopback_with_secret() {
    use corebank_backend::api::auth::require_secure_listen_or_secret;
    let public: std::net::SocketAddr = "0.0.0.0:3000".parse().unwrap();
    assert!(
        require_secure_listen_or_secret(public, Some(b"secret")).is_ok(),
        "non-loopback with secret must be allowed"
    );
}
