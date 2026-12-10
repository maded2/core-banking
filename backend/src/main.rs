use std::env;

fn main() {
    // Dev smoke check: confirm the local infrastructure endpoints are
    // configured. Later crates will consume these via config.
    let database_url = env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://corebank:corebank_dev@localhost:33449/corebank".into());
    let pulsar_url = env::var("PULSAR_SERVICE_URL")
        .unwrap_or_else(|_| "pulsar://localhost:6650".into());
    let pulsar_admin = env::var("PULSAR_ADMIN_URL")
        .unwrap_or_else(|_| "http://localhost:8080".into());

    println!("corebank-backend dev scaffold");
    println!("  DATABASE_URL      = {database_url}");
    println!("  PULSAR_SERVICE_URL= {pulsar_url}");
    println!("  PULSAR_ADMIN_URL  = {pulsar_admin}");
}
