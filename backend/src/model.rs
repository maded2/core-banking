use chrono::{DateTime, NaiveDate, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::money::Currency;

/// Product catalogue entry (FR-102, FR-204, FR-1001).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Product {
    pub id: Uuid,
    pub code: String,
    pub name: String,
    pub pays_interest: bool,
    /// Eligible currencies. Closed by default: empty means none (FR-204).
    pub eligible_currencies: Vec<Currency>,
    pub fee_schedule: serde_json::Value,
    pub min_balance: serde_json::Value,
}

/// Account lifecycle state (FR-107).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountStatus {
    Open,
    Frozen,
    Dormant,
    Closed,
}

impl AccountStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            AccountStatus::Open => "open",
            AccountStatus::Frozen => "frozen",
            AccountStatus::Dormant => "dormant",
            AccountStatus::Closed => "closed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "open" => Some(AccountStatus::Open),
            "frozen" => Some(AccountStatus::Frozen),
            "dormant" => Some(AccountStatus::Dormant),
            "closed" => Some(AccountStatus::Closed),
            _ => None,
        }
    }
}

/// An account: container, one type (via product), N currency balances (DR-01).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Account {
    pub id: Uuid,
    pub identifier: String,
    pub product_id: Uuid,
    pub status: AccountStatus,
    pub opened_on: NaiveDate,
    pub terms_snapshot: serde_json::Value,
}

/// Ownership role (FR-103).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OwnerRole {
    LegalOwner,
    BeneficialOwner,
}

impl OwnerRole {
    pub fn as_str(&self) -> &'static str {
        match self {
            OwnerRole::LegalOwner => "legal_owner",
            OwnerRole::BeneficialOwner => "beneficial_owner",
        }
    }
}

/// A currency balance within an account (FR-201).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Balance {
    pub account_id: Uuid,
    pub currency: Currency,
    pub origin: BalanceOrigin,
    pub created_on: NaiveDate,
}

/// How a balance came to exist (FR-201c, DR-04).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BalanceOrigin {
    Opened,
    AutoCreated,
}

impl BalanceOrigin {
    pub fn as_str(&self) -> &'static str {
        match self {
            BalanceOrigin::Opened => "opened",
            BalanceOrigin::AutoCreated => "auto_created",
        }
    }
}

/// Movement direction (BR-01).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Credit,
    Debit,
}

impl Direction {
    pub fn as_str(&self) -> &'static str {
        match self {
            Direction::Credit => "credit",
            Direction::Debit => "debit",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "credit" => Some(Direction::Credit),
            "debit" => Some(Direction::Debit),
            _ => None,
        }
    }
}

/// Deposit / movement lifecycle (FR-302, FR-402).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MovementStatus {
    Received,
    Cleared,
    Held,
    Failed,
    Reversed,
    Cancelled,
}

impl MovementStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            MovementStatus::Received => "received",
            MovementStatus::Cleared => "cleared",
            MovementStatus::Held => "held",
            MovementStatus::Failed => "failed",
            MovementStatus::Reversed => "reversed",
            MovementStatus::Cancelled => "cancelled",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "received" => Some(MovementStatus::Received),
            "cleared" => Some(MovementStatus::Cleared),
            "held" => Some(MovementStatus::Held),
            "failed" => Some(MovementStatus::Failed),
            "reversed" => Some(MovementStatus::Reversed),
            "cancelled" => Some(MovementStatus::Cancelled),
            _ => None,
        }
    }
}

/// One movement of money in exactly one currency (BR-01, FR-202).
/// Append-only: corrections are new movements, never edits (FR-902).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Movement {
    pub id: Uuid,
    pub account_id: Uuid,
    pub currency: Currency,
    pub amount: Decimal,
    pub direction: Direction,
    pub value_date: NaiveDate,
    pub booking_date: NaiveDate,
    pub channel: Option<String>,
    pub counterparty: Option<String>,
    pub status: MovementStatus,
    pub reason: Option<String>,
    pub counterpart_movement_id: Option<Uuid>,
    pub reference: Option<String>,
    pub source_of_funds: Option<String>,
    pub recorded_at: DateTime<Utc>,
}

/// An audit entry (FR-901): who / what / when / why.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditEntry {
    pub id: i64,
    pub occurred_at: DateTime<Utc>,
    pub actor: String,
    pub action: String,
    pub entity_type: String,
    pub entity_id: String,
    pub detail: serde_json::Value,
    pub reason: Option<String>,
}
