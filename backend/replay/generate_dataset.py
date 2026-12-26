#!/usr/bin/env python3
"""Deterministic synthetic banking dataset generator (100 accounts).

Combines the core patterns from:
  - mbazouz/synthetic-bank-dataset (relational customers/accounts/txns, US/UK/FR locales,
    salaries, rent, recurring subscriptions, daily spending)
  - kavyaturlapati/Synthetic-Financial-Data-Generator-Feature-Pipeline (scheduled paydays,
    recurring bills, real MCC codes, merchant table)
  - namebrandon/Sparkov_Data_Generation (customer demographics/addresses, categorized
    merchant spending over a configurable date range)
  - nandoabreu/mass-data-generator (CSVs of people, accounts, positive/negative txns)

Uses Python stdlib only for zero-dependency reproducibility.
"""

from __future__ import annotations

import argparse
import csv
import datetime as dt
import hashlib
import json
import random
import uuid
from pathlib import Path

ALL_CURRENCIES = ["GBP", "EUR", "USD", "HKD", "SGD", "JPY", "AUD", "CNY"]

LOCALES = {
    "UK": {
        "currency": "GBP",
        "cities": [
            ("London", "SW1A 1AA"),
            ("Manchester", "M1 1AE"),
            ("Bristol", "BS1 4DJ"),
            ("Edinburgh", "EH1 1YZ"),
            ("Leeds", "LS1 1UR"),
        ],
        "streets": ["Baker Street", "High Street", "King's Road", "Victoria Avenue", "Park Lane"],
        "first_names": [
            "Oliver", "Amelia", "George", "Isla", "Arthur", "Ava", "Noah", "Freya",
            "Leo", "Mia", "Oscar", "Willow", "Henry", "Grace", "Alfie", "Poppy",
        ],
        "last_names": [
            "Smith", "Jones", "Taylor", "Brown", "Wilson", "Evans", "Thomas", "Roberts",
            "Walker", "Wright", "Thompson", "White", "Hughes", "Edwards", "Green", "Hall",
        ],
        "salary_range": (2400.0, 6800.0),
        "rent_range": (950.0, 2200.0),
    },
    "US": {
        "currency": "USD",
        "cities": [
            ("New York", "10001"),
            ("Chicago", "60601"),
            ("Austin", "78701"),
            ("Seattle", "98101"),
            ("Boston", "02108"),
        ],
        "streets": ["Main St", "Oak Ave", "Market St", "Pine Rd", "Elm Blvd"],
        "first_names": [
            "Liam", "Olivia", "Ethan", "Emma", "Lucas", "Sophia", "Mason", "Charlotte",
            "Logan", "Harper", "James", "Evelyn", "Benjamin", "Abigail", "Jack", "Emily",
        ],
        "last_names": [
            "Johnson", "Williams", "Miller", "Davis", "Garcia", "Rodriguez", "Martinez",
            "Anderson", "Jackson", "Lee", "Perez", "Clark", "Lewis", "Young", "King", "Scott",
        ],
        "salary_range": (3200.0, 9200.0),
        "rent_range": (1200.0, 3100.0),
    },
    "FR": {
        "currency": "EUR",
        "cities": [
            ("Paris", "75001"),
            ("Lyon", "69001"),
            ("Bordeaux", "33000"),
            ("Lille", "59000"),
            ("Toulouse", "31000"),
        ],
        "streets": ["Rue de Rivoli", "Avenue Victor Hugo", "Boulevard Voltaire", "Rue Pasteur", "Allée Jean Jaurès"],
        "first_names": [
            "Gabriel", "Jade", "Léo", "Louise", "Raphaël", "Emma", "Louis", "Alice",
            "Maël", "Chloé", "Lucas", "Léa", "Adam", "Manon", "Hugo", "Camille",
        ],
        "last_names": [
            "Martin", "Bernard", "Dubois", "Thomas", "Robert", "Richard", "Petit", "Durand",
            "Leroy", "Moreau", "Simon", "Laurent", "Lefebvre", "Michel", "David", "Bertrand",
        ],
        "salary_range": (2200.0, 6200.0),
        "rent_range": (750.0, 1850.0),
    },
}

MERCHANTS = [
    ("M001", "Whole Foods Market", "5411", "groceries", "US"),
    ("M002", "Tesco Extra", "5411", "groceries", "UK"),
    ("M003", "Carrefour Market", "5411", "groceries", "FR"),
    ("M004", "Sainsbury's Local", "5411", "groceries", "UK"),
    ("M005", "Trader Joe's", "5411", "groceries", "US"),
    ("M006", "Monoprix", "5411", "groceries", "FR"),
    ("M007", "Pret A Manger", "5812", "dining", "UK"),
    ("M008", "Chipotle Mexican Grill", "5812", "dining", "US"),
    ("M009", "Paul Boulangerie", "5812", "dining", "FR"),
    ("M010", "Starbucks Coffee", "5814", "dining", "US"),
    ("M011", "Dishoom", "5812", "dining", "UK"),
    ("M012", "Bistrot Paul Bert", "5812", "dining", "FR"),
    ("M013", "EDF Energy", "4900", "utilities", "FR"),
    ("M014", "British Gas", "4900", "utilities", "UK"),
    ("M015", "ConEdison", "4900", "utilities", "US"),
    ("M016", "Thames Water", "4900", "utilities", "UK"),
    ("M017", "StreamFlix Media", "5815", "subscription", "US"),
    ("M018", "CloudTune Music", "5815", "subscription", "UK"),
    ("M019", "Orange Telecom", "4899", "subscription", "FR"),
    ("M020", "PureGym", "7997", "subscription", "UK"),
    ("M021", "CloudBox SaaS", "5734", "subscription", "US"),
    ("M022", "Transport for London", "4111", "transit", "UK"),
    ("M023", "SNCF Connect", "4111", "transit", "FR"),
    ("M024", "MTA Subway", "4111", "transit", "US"),
    ("M025", "John Lewis", "5311", "retail", "UK"),
    ("M026", "Target", "5311", "retail", "US"),
    ("M027", "Fnac", "5311", "retail", "FR"),
    ("M028", "Eurostar", "4511", "travel", "UK"),
    ("M029", "CVS Pharmacy", "5912", "health", "US"),
    ("M030", "Oakwood Residential Lettings", "6513", "rent", "UK"),
]

# Deterministic UUIDv4-formatted IDs from namespace + key
NAMESPACE = uuid.UUID("a3f0c8e2-7c9a-4d1b-9e6a-0f1d2c3b4a5e")


def det_uuid(key: str) -> str:
    return str(uuid.uuid5(NAMESPACE, key))


def round_money(amount: float, currency: str) -> str:
    if currency == "JPY":
        return f"{int(round(amount))}"
    return f"{amount:.2f}"


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def generate(out_dir: Path, num_accounts: int, seed: int, start_date: dt.date, days: int) -> None:
    rng = random.Random(seed)
    out_dir.mkdir(parents=True, exist_ok=True)

    locale_order = ["UK", "US", "FR"]
    customers = []
    accounts = []

    for idx in range(num_accounts):
        locale = locale_order[idx % 3]
        spec = LOCALES[locale]
        first = rng.choice(spec["first_names"])
        last = rng.choice(spec["last_names"])
        city, postcode = rng.choice(spec["cities"])
        street_no = rng.randint(1, 220)
        street = rng.choice(spec["streets"])
        dob_year = rng.randint(1962, 2002)
        dob_month = rng.randint(1, 12)
        dob_day = rng.randint(1, 28)

        customer_id = det_uuid(f"customer:{idx:03d}")
        account_id = det_uuid(f"account:{idx:03d}")
        product_code = "SAVINGS" if idx >= 60 else "CURRENT"
        base_ccy = spec["currency"]
        # Seed every account with a realistic opening balance before the replay month
        if product_code == "SAVINGS":
            initial_funding = round(rng.uniform(8000.0, 45000.0), 2)
        else:
            initial_funding = round(rng.uniform(2500.0, 12000.0), 2)

        salary_amt = round(rng.uniform(*spec["salary_range"]), 2)
        rent_amt = round(rng.uniform(*spec["rent_range"]), 2)
        payday_1 = start_date + dt.timedelta(days=13)
        payday_2 = start_date + dt.timedelta(days=27)

        customers.append({
            "customer_id": customer_id,
            "customer_ref": f"CUST-{idx+1:04d}",
            "locale": locale,
            "first_name": first,
            "last_name": last,
            "email": f"{first.lower()}.{last.lower()}.{idx+1}@example.test".replace("é", "e").replace("ë", "e").replace("à", "a"),
            "dob": f"{dob_year:04d}-{dob_month:02d}-{dob_day:02d}",
            "address": f"{street_no} {street}",
            "city": city,
            "postcode": postcode,
            "segment": "premier" if initial_funding > 15000 else "mass_affluent" if initial_funding > 7000 else "retail",
            "salary_amount": round_money(salary_amt, base_ccy),
            "rent_amount": round_money(rent_amt, base_ccy),
            "payday_1": payday_1.isoformat(),
            "payday_2": payday_2.isoformat(),
        })

        accounts.append({
            "account_idx": idx,
            "account_ref": f"ACC-{idx+1:04d}",
            "account_id": account_id,
            "customer_id": customer_id,
            "locale": locale,
            "product_code": product_code,
            "base_currency": base_ccy,
            "eligible_currencies": "|".join(ALL_CURRENCIES),
            "opened_on": (start_date - dt.timedelta(days=30)).isoformat(),
            "initial_funding": round_money(initial_funding, base_ccy),
            "dormancy_candidate": "true" if idx in (98, 99) else "false",
        })

    # Write merchants.csv
    merchants_path = out_dir / "merchants.csv"
    with merchants_path.open("w", newline="") as f:
        w = csv.writer(f)
        w.writerow(["merchant_id", "name", "mcc", "category", "locale"])
        for m in MERCHANTS:
            w.writerow(m)

    # Write customers.csv
    customers_path = out_dir / "customers.csv"
    with customers_path.open("w", newline="") as f:
        w = csv.DictWriter(f, fieldnames=list(customers[0].keys()))
        w.writeheader()
        w.writerows(customers)

    # Write accounts.csv
    accounts_path = out_dir / "accounts.csv"
    with accounts_path.open("w", newline="") as f:
        w = csv.DictWriter(f, fieldnames=list(accounts[0].keys()))
        w.writeheader()
        w.writerows(accounts)

    # Generate chronological transactions.csv
    txns = []
    seq = 0

    def next_txn_id(prefix: str) -> str:
        nonlocal seq
        seq += 1
        return f"{prefix}-{seq:06d}"

    merchants_by_cat: dict[str, list[tuple]] = {}
    for m in MERCHANTS:
        merchants_by_cat.setdefault(m[3], []).append(m)

    subs_pool = merchants_by_cat["subscription"]
    util_pool = merchants_by_cat["utilities"]
    daily_cats = ["groceries", "dining", "transit", "retail", "health"]
    fx_targets = {
        "GBP": ["EUR", "USD", "JPY"],
        "USD": ["EUR", "GBP", "JPY"],
        "EUR": ["GBP", "USD", "SGD"],
    }

    for day_offset in range(days):
        cur_date = start_date + dt.timedelta(days=day_offset)
        cur_str = cur_date.isoformat()

        for acc, cust in zip(accounts, customers):
            idx = acc["account_idx"]
            base_ccy = acc["base_currency"]
            acc_ref = acc["account_ref"]
            is_dormant_cand = acc["dormancy_candidate"] == "true"

            # Keep two accounts quiet for dormancy scan testing (EOD suite)
            if is_dormant_cand:
                continue

            # 1) Scheduled payday salary deposits (half-monthly)
            if cur_str in (cust["payday_1"], cust["payday_2"]):
                gross = float(cust["salary_amount"])
                half_pay = round(gross / 2.0, 2)
                txns.append({
                    "txn_id": next_txn_id("SAL"),
                    "idempotency_key": f"sal-{acc_ref}-{cur_str}",
                    "value_date": cur_str,
                    "kind": "deposit_cleared",
                    "account_ref": acc_ref,
                    "counterparty_account_ref": "",
                    "currency": base_ccy,
                    "target_currency": "",
                    "amount": round_money(half_pay, base_ccy),
                    "direction": "credit",
                    "channel": "payroll_bacs" if acc["locale"] == "UK" else "ach" if acc["locale"] == "US" else "sepa_sct",
                    "merchant_id": "",
                    "mcc": "",
                    "category": "salary",
                    "counterparty": f"Employer Payroll ({acc['locale']})",
                    "note": "Scheduled salary credit",
                })

            # 2) Monthly rent / mortgage (outbound payment on day 2 for current accounts)
            if acc["product_code"] == "CURRENT" and day_offset == 1:
                rent = float(cust["rent_amount"])
                txns.append({
                    "txn_id": next_txn_id("RNT"),
                    "idempotency_key": f"rent-{acc_ref}-{cur_str}",
                    "value_date": cur_str,
                    "kind": "payment_completed",
                    "account_ref": acc_ref,
                    "counterparty_account_ref": "",
                    "currency": base_ccy,
                    "target_currency": "",
                    "amount": round_money(rent, base_ccy),
                    "direction": "debit",
                    "channel": "faster_payments" if acc["locale"] == "UK" else "ach" if acc["locale"] == "US" else "sepa_sct",
                    "merchant_id": "M030",
                    "mcc": "6513",
                    "category": "rent",
                    "counterparty": "Oakwood Residential Lettings",
                    "note": "Monthly rent payment",
                })

            # 3) Recurring subscriptions on days 4 and 18 (current accounts)
            if acc["product_code"] == "CURRENT" and day_offset in (3, 17):
                m = subs_pool[(idx + day_offset) % len(subs_pool)]
                amt = round(rng.uniform(9.99, 49.99), 2)
                txns.append({
                    "txn_id": next_txn_id("SUB"),
                    "idempotency_key": f"sub-{acc_ref}-{cur_str}-{m[0]}",
                    "value_date": cur_str,
                    "kind": "payment_completed",
                    "account_ref": acc_ref,
                    "counterparty_account_ref": "",
                    "currency": base_ccy,
                    "target_currency": "",
                    "amount": round_money(amt, base_ccy),
                    "direction": "debit",
                    "channel": "card_recurring",
                    "merchant_id": m[0],
                    "mcc": m[2],
                    "category": m[3],
                    "counterparty": m[1],
                    "note": "Recurring subscription",
                })

            # 4) Utilities bill on day 10
            if acc["product_code"] == "CURRENT" and day_offset == 9:
                locale_utils = [u for u in util_pool if u[4] == acc["locale"]] or util_pool
                m = rng.choice(locale_utils)
                amt = round(rng.uniform(45.0, 165.0), 2)
                txns.append({
                    "txn_id": next_txn_id("UTL"),
                    "idempotency_key": f"utl-{acc_ref}-{cur_str}",
                    "value_date": cur_str,
                    "kind": "payment_completed",
                    "account_ref": acc_ref,
                    "counterparty_account_ref": "",
                    "currency": base_ccy,
                    "target_currency": "",
                    "amount": round_money(amt, base_ccy),
                    "direction": "debit",
                    "channel": "direct_debit",
                    "merchant_id": m[0],
                    "mcc": m[2],
                    "category": m[3],
                    "counterparty": m[1],
                    "note": "Monthly utility bill",
                })

            # 5) Daily categorized merchant spending (higher frequency on current accounts)
            spend_prob = 0.52 if acc["product_code"] == "CURRENT" else 0.08
            if rng.random() < spend_prob:
                cat = rng.choice(daily_cats)
                pool = merchants_by_cat[cat]
                locale_match = [m for m in pool if m[4] == acc["locale"]] or pool
                m = rng.choice(locale_match)
                if cat == "groceries":
                    amt = round(rng.uniform(18.0, 145.0), 2)
                elif cat == "dining":
                    amt = round(rng.uniform(8.5, 85.0), 2)
                elif cat == "transit":
                    amt = round(rng.uniform(2.8, 35.0), 2)
                elif cat == "retail":
                    amt = round(rng.uniform(22.0, 190.0), 2)
                else:
                    amt = round(rng.uniform(12.0, 75.0), 2)

                txns.append({
                    "txn_id": next_txn_id("CRD"),
                    "idempotency_key": f"crd-{acc_ref}-{cur_str}-{seq+1}",
                    "value_date": cur_str,
                    "kind": "payment_completed",
                    "account_ref": acc_ref,
                    "counterparty_account_ref": "",
                    "currency": base_ccy,
                    "target_currency": "",
                    "amount": round_money(amt, base_ccy),
                    "direction": "debit",
                    "channel": "card_pos",
                    "merchant_id": m[0],
                    "mcc": m[2],
                    "category": cat,
                    "counterparty": m[1],
                    "note": f"{cat.title()} purchase",
                })

            # 6) Internal transfers (e.g. current -> savings or peer transfer)
            if acc["product_code"] == "CURRENT" and day_offset in (6, 20) and idx % 2 == 0:
                target_idx = 60 + (idx % 38)  # Savings account (avoid dormant 98, 99)
                target_acc = accounts[target_idx]
                if target_acc["base_currency"] == base_ccy:
                    amt = round(rng.uniform(100.0, 500.0), 2)
                    txns.append({
                        "txn_id": next_txn_id("TRF"),
                        "idempotency_key": f"trf-{acc_ref}-{cur_str}-{target_acc['account_ref']}",
                        "value_date": cur_str,
                        "kind": "internal_transfer",
                        "account_ref": acc_ref,
                        "counterparty_account_ref": target_acc["account_ref"],
                        "currency": base_ccy,
                        "target_currency": base_ccy,
                        "amount": round_money(amt, base_ccy),
                        "direction": "debit",
                        "channel": "internal",
                        "merchant_id": "",
                        "mcc": "",
                        "category": "transfer",
                        "counterparty": target_acc["account_ref"],
                        "note": "Monthly savings transfer",
                    })

            # 7) FX conversions (cross-currency balances incl. JPY)
            if day_offset == 12 and idx % 4 == 0:
                target_ccy = rng.choice(fx_targets[base_ccy])
                amt = round(rng.uniform(120.0, 450.0), 2)
                txns.append({
                    "txn_id": next_txn_id("FXC"),
                    "idempotency_key": f"fx-{acc_ref}-{cur_str}-{target_ccy}",
                    "value_date": cur_str,
                    "kind": "fx_conversion",
                    "account_ref": acc_ref,
                    "counterparty_account_ref": "",
                    "currency": base_ccy,
                    "target_currency": target_ccy,
                    "amount": round_money(amt, base_ccy),
                    "direction": "debit",
                    "channel": "fx_desk",
                    "merchant_id": "",
                    "mcc": "",
                    "category": "fx_conversion",
                    "counterparty": f"FX {base_ccy}->{target_ccy}",
                    "note": "Multi-currency balance conversion",
                })

            # 8) Held deposit -> released deposit (first 15 accounts)
            if day_offset == 5 and idx < 15:
                amt = round(rng.uniform(250.0, 900.0), 2)
                txns.append({
                    "txn_id": next_txn_id("HLD"),
                    "idempotency_key": f"hld-{acc_ref}-{cur_str}",
                    "value_date": cur_str,
                    "kind": "deposit_hold_release",
                    "account_ref": acc_ref,
                    "counterparty_account_ref": "",
                    "currency": base_ccy,
                    "target_currency": "",
                    "amount": round_money(amt, base_ccy),
                    "direction": "credit",
                    "channel": "wire",
                    "merchant_id": "",
                    "mcc": "",
                    "category": "hold_release",
                    "counterparty": "Large Inbound Credit Check",
                    "note": "Deposit received, held for review, then released",
                })

            # 9) Deposit reversal (linked reversal movement, append-only test)
            if day_offset == 15 and idx < 10:
                amt = round(rng.uniform(75.0, 260.0), 2)
                txns.append({
                    "txn_id": next_txn_id("REV"),
                    "idempotency_key": f"rev-{acc_ref}-{cur_str}",
                    "value_date": cur_str,
                    "kind": "deposit_reversal",
                    "account_ref": acc_ref,
                    "counterparty_account_ref": "",
                    "currency": base_ccy,
                    "target_currency": "",
                    "amount": round_money(amt, base_ccy),
                    "direction": "credit",
                    "channel": "inbound_reversal_test",
                    "merchant_id": "",
                    "mcc": "",
                    "category": "reversal",
                    "counterparty": "Returned Check / Reversal",
                    "note": "Cleared deposit reversed via linked debit",
                })

            # 10) Failed outbound payment (scheme status mapping test)
            if day_offset == 22 and idx in range(10, 20):
                amt = round(rng.uniform(40.0, 180.0), 2)
                txns.append({
                    "txn_id": next_txn_id("FLP"),
                    "idempotency_key": f"flp-{acc_ref}-{cur_str}",
                    "value_date": cur_str,
                    "kind": "payment_failed",
                    "account_ref": acc_ref,
                    "counterparty_account_ref": "",
                    "currency": base_ccy,
                    "target_currency": "",
                    "amount": round_money(amt, base_ccy),
                    "direction": "debit",
                    "channel": "external_scheme",
                    "merchant_id": "",
                    "mcc": "",
                    "category": "payment_failed",
                    "counterparty": "Unreachable Beneficiary Bank",
                    "note": "Scheme RJCT maps to failed; reservation released",
                })

            # 11) Custom bonus / refund credits (mass-data-generator style +/- entries)
            if day_offset == 24 and idx % 5 == 0:
                amt = round(rng.uniform(30.0, 320.0), 2)
                txns.append({
                    "txn_id": next_txn_id("CRD"),
                    "idempotency_key": f"bonus-{acc_ref}-{cur_str}",
                    "value_date": cur_str,
                    "kind": "deposit_cleared",
                    "account_ref": acc_ref,
                    "counterparty_account_ref": "",
                    "currency": base_ccy,
                    "target_currency": "",
                    "amount": round_money(amt, base_ccy),
                    "direction": "credit",
                    "channel": "merchant_refund",
                    "merchant_id": "M025" if acc["locale"] == "UK" else "M026" if acc["locale"] == "US" else "M027",
                    "mcc": "5311",
                    "category": "refund",
                    "counterparty": "Merchant Refund / Cashback",
                    "note": "Positive adjustment credit",
                })

    txns_path = out_dir / "transactions.csv"
    with txns_path.open("w", newline="") as f:
        w = csv.DictWriter(f, fieldnames=list(txns[0].keys()))
        w.writeheader()
        w.writerows(txns)

    kind_counts: dict[str, int] = {}
    locale_counts: dict[str, int] = {}
    product_counts: dict[str, int] = {}
    for t in txns:
        kind_counts[t["kind"]] = kind_counts.get(t["kind"], 0) + 1
    for a in accounts:
        locale_counts[a["locale"]] = locale_counts.get(a["locale"], 0) + 1
        product_counts[a["product_code"]] = product_counts.get(a["product_code"], 0) + 1

    manifest = {
        "seed": seed,
        "generated_for_period": {
            "from": start_date.isoformat(),
            "to": (start_date + dt.timedelta(days=days - 1)).isoformat(),
            "days": days,
        },
        "sources_modeled": [
            "mbazouz/synthetic-bank-dataset",
            "kavyaturlapati/Synthetic-Financial-Data-Generator-Feature-Pipeline",
            "namebrandon/Sparkov_Data_Generation",
            "nandoabreu/mass-data-generator",
        ],
        "counts": {
            "customers": len(customers),
            "accounts": len(accounts),
            "merchants": len(MERCHANTS),
            "transactions": len(txns),
            "by_locale": locale_counts,
            "by_product": product_counts,
            "by_txn_kind": kind_counts,
        },
        "sha256": {
            "customers.csv": sha256_file(customers_path),
            "accounts.csv": sha256_file(accounts_path),
            "merchants.csv": sha256_file(merchants_path),
            "transactions.csv": sha256_file(txns_path),
        },
    }
    manifest_path = out_dir / "manifest.json"
    manifest_path.write_text(json.dumps(manifest, indent=2) + "\n")
    print(json.dumps(manifest, indent=2))


def main() -> None:
    parser = argparse.ArgumentParser(description="Generate deterministic 100-account synthetic replay CSVs.")
    parser.add_argument("--out-dir", type=Path, default=Path(__file__).resolve().parent / "fixtures")
    parser.add_argument("--accounts", type=int, default=100)
    parser.add_argument("--seed", type=int, default=42)
    parser.add_argument("--start-date", type=dt.date.fromisoformat, default=dt.date(2026, 11, 1))
    parser.add_argument("--days", type=int, default=30)
    args = parser.parse_args()
    generate(args.out_dir, args.accounts, args.seed, args.start_date, args.days)


if __name__ == "__main__":
    main()
