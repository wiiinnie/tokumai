//! Card plans as blind notes: a Stripe subscription that pays for notes, never for an
//! account.
//!
//! The legacy path (`plan.create` / `plan.status`, in `subscriptions`) opens a checkout for
//! the signed-in account and binds the subscription to it, so the book holds a payer →
//! account row. Here nothing is signed by the account. The app opens the checkout under a
//! throwaway envelope and gives the TAG of a card claim, a secret derived from its phrase
//! (`tokumai_core::notes::card_claim`); Stripe keeps the tag on the checkout and on the
//! subscription. Whoever later shows the claim itself may read the subscription, mint its
//! months as notes (`note.mint`, proof `stripe`) and change its tier. The book records the
//! minting as it does for the App Store — under the payment's reference, not an account —
//! and the account only ever redeems notes. Design: docs/blind-tokens.md, "Card plans".
//!
//! - `card.open`   — tier, interval, consent, the claim's tag → a Stripe checkout;
//! - `card.claim`  — the checkout session and the claim → the subscription, once paid;
//! - `card.find`   — the claim → the subscriptions that carry its tag (a restored phone);
//! - `card.state`  — a subscription and its claim → the period last paid, and its tier;
//! - `card.change` — a subscription and its claim → another tier from the next period.
//!
//! A change waits for the next period on purpose: an upgrade charged at once would be a
//! note for part of a month at a tier the month's first note does not have, and the
//! minting is one note per payment and month. What a note is minted at is read from the
//! invoice Stripe last charged, so a change set for the next period mints nothing early.

use crate::service::{error, Enclave};
use crate::stripe::{Card, MoneyBack, PaidPeriod};
use serde_json::{json, Value};
use tokumai_core::notes as core_notes;
use tokumai_core::subscription::TIERS;

fn body_of(body: &str) -> Value {
    serde_json::from_str(body).unwrap_or(Value::Null)
}

fn str_of<'a>(b: &'a Value, key: &str) -> &'a str {
    b.get(key).and_then(|x| x.as_str()).unwrap_or("").trim()
}

fn final_error(msg: &str) -> Value {
    json!({ "kind": "error", "error": msg, "final": true })
}

/// A claim's tag, from the claim as the app sends it (hex).
fn tag_of(claim_hex: &str) -> Option<String> {
    core_notes::claim_from_hex(claim_hex).map(|c| core_notes::claim_tag(&c))
}

/// Whether the claim is the one the subscription was bought with. A refusal that is final:
/// a claim does not become right by asking again.
fn claim_matches(card: &Card, claim_hex: &str) -> Result<(), String> {
    let tag = tag_of(claim_hex).ok_or("final: not a claim")?;
    if card.claim_tag.is_empty() || card.claim_tag != tag {
        return Err("final: this subscription was not bought with this claim".into());
    }
    Ok(())
}

/// What the app shows of a paid period.
fn period_json(sub: &str, p: &PaidPeriod, renews: bool) -> Value {
    json!({ "kind": "card.state", "subscription": sub, "tier": p.tier, "yearly": p.yearly, "startMs": p.start_ms, "untilMs": p.end_ms, "renews": renews })
}

/// `Err("final: …")` → a final error answer; anything else → an ordinary one.
fn answer_err(e: String) -> Value {
    match e.strip_prefix("final: ") {
        Some(m) => final_error(m),
        None => error(&e),
    }
}

impl Enclave {
    pub(crate) async fn card_dispatch(&self, op: &str, body: &str, now: u64) -> Value {
        if self.stripe.is_none() {
            return error("plans are not sold by card here");
        }
        let b = body_of(body);
        match op {
            "card.open" => self.card_open(&b).await,
            "card.claim" => self.card_claim(&b).await,
            "card.find" => self.card_find(&b).await,
            "card.state" => match self.card_checked(str_of(&b, "subscription"), str_of(&b, "claim")).await {
                Ok(card) => match card.paid {
                    Some(p) => period_json(str_of(&b, "subscription"), &p, card.renews),
                    None => json!({ "kind": "card.unpaid" }),
                },
                Err(e) => answer_err(e),
            },
            "card.change" => self.card_change(&b, now).await,
            _ => error("unknown operation"),
        }
    }

    /// The subscription, once the claim shown is the one it was bought with.
    async fn card_checked(&self, sub: &str, claim_hex: &str) -> Result<Card, String> {
        let stripe = self.stripe.as_ref().ok_or("plans are not sold by card here")?;
        if sub.is_empty() {
            return Err("final: no subscription named".into());
        }
        let card = stripe.card(sub).await?;
        claim_matches(&card, claim_hex)?;
        Ok(card)
    }

    /// The period a claimed subscription last paid for — what `note.mint` mints from.
    /// Errors that are about the payment, not the moment, say "final: ".
    pub(crate) async fn card_paid(&self, sub: &str, claim_hex: &str) -> Result<PaidPeriod, String> {
        let card = self.card_checked(sub, claim_hex).await?;
        if card.back != MoneyBack::None {
            return Err("final: this subscription was refunded and has ended".into());
        }
        card.paid.ok_or_else(|| "this subscription is not paid yet".into())
    }

    async fn card_open(&self, b: &Value) -> Value {
        let Some(stripe) = &self.stripe else { return error("plans are not sold by card here") };
        let tier = b.get("tier").and_then(|t| t.as_u64()).unwrap_or(u64::MAX) as usize;
        let yearly = b.get("yearly").and_then(|y| y.as_bool()).unwrap_or(false);
        if tier >= TIERS.len() {
            return error("no such plan");
        }
        let Some(version) = crate::subscriptions::consent_given(b) else { return error("both confirmations are needed before a plan can be ordered") };
        let tag = str_of(b, "tag");
        if tag.len() != 64 || !tag.bytes().all(|c| c.is_ascii_hexdigit()) {
            return error("no claim to open the checkout under");
        }
        // Whether this phrase already holds a running plan is the app's to know; the
        // enclave cannot ask without the account, and must not.
        let reference = format!("card{}", hex::encode(rand::random::<[u8; 12]>()));
        match stripe.create_subscription(tier, yearly, &reference, &tag.to_ascii_lowercase(), version, true).await {
            Ok((session, checkout, expires)) => json!({ "kind": "card.open", "session": session, "checkout": checkout, "expiresAt": expires }),
            Err(e) => error(&e),
        }
    }

    async fn card_claim(&self, b: &Value) -> Value {
        let Some(stripe) = &self.stripe else { return error("plans are not sold by card here") };
        let Some(tag) = tag_of(str_of(b, "claim")) else { return final_error("not a claim") };
        // The session id travels through a browser; the claim does not. Whoever learned
        // the one without the other gets nothing (audit M2, as for the legacy path).
        match stripe.checkout_subscription(str_of(b, "session")).await {
            Ok(Some((sub, t))) if t == tag => json!({ "kind": "card.paid", "subscription": sub }),
            Ok(Some(_)) => final_error("this checkout was not opened with this claim"),
            Ok(None) => json!({ "kind": "card.pending" }),
            Err(e) => error(&e),
        }
    }

    async fn card_find(&self, b: &Value) -> Value {
        let Some(stripe) = &self.stripe else { return error("plans are not sold by card here") };
        let Some(tag) = tag_of(str_of(b, "claim")) else { return final_error("not a claim") };
        match stripe.find_by_claim(&tag).await {
            Ok(subs) => json!({ "kind": "card.found", "subscriptions": subs }),
            Err(e) => error(&e),
        }
    }

    async fn card_change(&self, b: &Value, now: u64) -> Value {
        let Some(stripe) = &self.stripe else { return error("plans are not sold by card here") };
        let sub = str_of(b, "subscription").to_string();
        let tier = b.get("tier").and_then(|t| t.as_u64()).unwrap_or(u64::MAX) as usize;
        let yearly = b.get("yearly").and_then(|y| y.as_bool()).unwrap_or(false);
        if tier >= TIERS.len() {
            return error("no such plan");
        }
        let card = match self.card_checked(&sub, str_of(b, "claim")).await {
            Ok(c) => c,
            Err(e) => return answer_err(e),
        };
        let Some(paid) = card.paid else { return error("this subscription is not paid yet") };
        if card.back != MoneyBack::None || !card.renews || paid.end_ms <= now {
            return error("this plan does not renew, so there is no next period to change");
        }
        if paid.yearly != yearly {
            return error("switching between monthly and yearly is not a change of plan: cancel this one, and subscribe to the other once its period has ended");
        }
        // Not charged now, so a retry cannot charge twice: the reference is only Stripe's
        // idempotency key, and a fresh one lets the same change be asked for again after
        // it was undone.
        let reference = format!("cardchg-{}", hex::encode(rand::random::<[u8; 8]>()));
        match stripe.change_subscription(&sub, tier, yearly, false, &reference).await {
            Ok(t) => json!({ "kind": "card.changed", "tier": t, "fromMs": paid.end_ms }),
            Err(e) => error(&e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(tag: &str) -> Card {
        Card { claim_tag: tag.into(), paid: None, back: MoneyBack::None, renews: true }
    }

    #[test]
    fn only_the_claim_a_subscription_was_bought_with_opens_it() {
        let seed = [7u8; 32];
        let c0 = core_notes::card_claim(&seed, 0);
        let c1 = core_notes::card_claim(&seed, 1);
        let sub = card(&core_notes::claim_tag(&c0));
        assert!(claim_matches(&sub, &hex::encode(c0)).is_ok());
        assert!(claim_matches(&sub, &hex::encode(c1)).unwrap_err().starts_with("final: "));
        // The tag itself is not the claim: whoever reads Stripe's metadata gets nothing.
        assert!(claim_matches(&sub, &core_notes::claim_tag(&c0)).is_err());
        assert!(claim_matches(&sub, "not hex").is_err());
        // A legacy subscription, bound to an account, carries no claim at all.
        assert!(claim_matches(&card(""), &hex::encode(c0)).is_err());
    }

    #[test]
    fn a_final_refusal_says_so() {
        assert_eq!(answer_err("final: no".into())["final"], true);
        assert!(answer_err("busy".into()).get("final").is_none());
    }
}
