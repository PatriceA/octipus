//! One Companion basis check against `DATABASE_URL`, for the decision sets
//! (`conformance/src/decisions.ts`, `BACKEND=rust`). Reads
//! `{basis, sessionId, userId, trigger, goal: {ownerInputs: [{text, messageId?}]} | null, thisTurn}`
//! on stdin and prints `{"actual":"allow"}` or `{"actual":"refuse","reason":…}`.
//! A failed query or bad input exits 1 (the eval counts an error).

use std::io::Read;

use octipus_memory::companion_basis::{BasisError, OwnerInput, verify_companion_basis};
use serde_json::{Value, json};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input)?;
    let req: Value = serde_json::from_str(&input)?;
    let field = |k: &str| req[k].as_str().ok_or_else(|| format!("missing {k}"));
    let goal: Option<Vec<OwnerInput>> = req["goal"]["ownerInputs"].as_array().map(|inputs| {
        inputs
            .iter()
            .map(|i| OwnerInput {
                text: i["text"].as_str().unwrap_or_default().to_owned(),
                message_id: i["messageId"].as_str().map(str::to_owned),
            })
            .collect()
    });
    let db = sqlx::PgPool::connect(&std::env::var("DATABASE_URL")?).await?;
    let result = verify_companion_basis(
        &db,
        &req["basis"],
        field("sessionId")?,
        field("userId")?,
        field("trigger")?,
        goal.as_deref(),
        req["thisTurn"].as_bool().unwrap_or(false),
    )
    .await;
    db.close().await;
    let out = match result {
        Ok(_) => json!({ "actual": "allow" }),
        Err(BasisError::Refused(reason)) => json!({ "actual": "refuse", "reason": reason }),
        Err(err) => return Err(err.into()),
    };
    println!("{out}");
    Ok(())
}
