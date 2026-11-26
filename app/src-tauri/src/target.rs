//! Which enclave this build talks to, and what it accepts as proof.
//!
//! A release build knows the published enclave's Nym address and the measurements of the
//! published images — nothing else, and no simulator. Until the first enclave is published
//! both lists are empty, and a release build connects to nothing.
//!
//! A debug build talks to the simulated enclave on this machine (`tokumai-enclave-dev
//! --mix`): its address and simulator key are read from the repo's `dev-data/` (or
//! `TOKUMAI_DEV_DATA`).
//!
//! If `dev-data/probe.json` exists (written by `deploy/aws/probe.sh deploy`), it talks to
//! that REAL Nitro enclave instead: the proof is then checked against the AWS root and the
//! image named there, exactly as a release build would. `TOKUMAI_ENCLAVE` and
//! `TOKUMAI_PCR0` override both.

use std::path::PathBuf;
use tokumai_attest::Policy;

/// The published enclave's doors (its Nym addresses, comma-separated), and the images a
/// release accepts. Several doors mean a gateway can be down without tokumai being
/// unreachable; they all lead to the same enclave.
///
/// 0.7.0 (zizzolo), 2026-09-29: the three doors DE01, AT01, CH01, whose identities are
/// sealed and therefore survive every redeploy. Two images, because App Review and
/// TestFlight buy in Apple's SANDBOX and only the sandbox image honours those receipts:
///
/// - `tokumai-zizzolo-sandbox` (FEATURES=nitro,apple-sandbox), running during review;
/// - `tokumai-zizzolo` (FEATURES=nitro), the production image, deployed at the same
///   addresses once the app is approved.
///
/// The sandbox measurement is a mint for anyone with a sandbox account and must leave
/// this list — and the KMS policy — before real money is in the book (docs/terms-notes.md).
const RELEASE_ENCLAVE: Option<&str> = Some(concat!(
    "nbnWr8CugHhRFvpKUJtuTjM5XA56pSJa2aUAiBaQoWE.HsRNYPx7FY3LsYtsZrCASovcnNRo6FvKPFg3By6PpWcw@38zcSsvjXsAX7C28ko2H3Lt55X4TYxfZYkPADxKXZHUj,",
    "DVpFrxQrWmURn4ztD7Hi8LBEywvEvtA726x5ioHf2WYa.ALh5osBxzqddxaAekRm2tciimg844m8nm4BJ1kMSq4nn@98FmUvDdQYEeV1ioi5NpFK7DoeHphVECndaG7fkRUsaF,",
    "GPscM2poKqpkHdDD3JPGEHiLHufBNRtQyLsvjrMUHQ3o.FhmyxZfn6dHvxASzcR44foa2TjMrCHmm8sQJziAQD3ds@6KZ96sPW6BBcgmghYb7c7BtCXgAEr1nmwnJzzRsszyhe"
));
const RELEASE_MEASUREMENTS: &[&str] = &[
    // tokumai-support-sandbox — support reports through the mixnet (`support.*`,
    // `admin.ticket*`), the count of waiting ones in the pulse line
    // (deploy/enclave/measurements/support-sandbox.json); sandbox receipts
    "67d8f5190514f477d6c5a02fbd76dddf856aa8c82b7501d2a4cc691f6b8980b3a1552ba7009c95f620d7eed857025687",
    // tokumai-spaces-sandbox — the read_memory instruction without placeholders, and
    // asking the model neither to describe how the memory is filed nor to claim it has
    // saved something (deploy/enclave/measurements/spaces-sandbox.json); sandbox receipts
    "9fc700fc6f25010a72f1d7094066d6eeda7632be77a525abd6f177e96b59804c7f304977b9ce056c8739600577994a08",
    // tokumai-spaces — production, the same code without the sandbox feature
    "098cc080bf82508186feb9b2d0df4ba6620288725660774968047c52bd931b11d177e9a5afe03a9c5e98b09ec1355057",
    // The two below are what runs until the spaces images are deployed; they leave this
    // list (and the KMS policy) once those are.
    // tokumai-search-sandbox — the Memory Palace with Gemini's search carried out by the
    // enclave beside read_memory (deploy/enclave/measurements/search-sandbox.json);
    // sandbox receipts
    "d535d773f89ff5b21a79802b884145cd527ace716e893a922d28e23e23600612bb4d0e048b8bf7a06e1074afe6e6c7a9",
    // tokumai-search — production, the same code without the sandbox feature
    "c297862ad964f8758e10eb2965caa2106c1fba8fb3c56777f76fe98dcc4658c8ee03801b5b84d7b2a8ef70586346b9cf",
];

fn dev_data() -> PathBuf {
    std::env::var_os("TOKUMAI_DEV_DATA").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../dev-data")))
}

/// What `deploy/aws/probe.sh` writes about a running probe: {"addresses": [ … ], "pcr0": …}
/// (or a single "address", as it used to).
fn probe() -> Option<(String, String)> {
    // A phone cannot read the Mac's dev-data, so a debug build for a device carries the
    // probe it was built against (see `build.rs`). The FILE still wins where it exists: on
    // the machine that deploys, the newest deploy should beat the last build.
    let baked = || match (option_env!("TOKUMAI_BAKED_ENCLAVE"), option_env!("TOKUMAI_BAKED_PCR0")) {
        (Some(a), Some(p)) if !a.is_empty() && p.len() == 96 => Some((a.to_string(), p.to_string())),
        _ => None,
    };
    let Ok(raw) = std::fs::read_to_string(dev_data().join("probe.json")) else { return baked() };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else { return baked() };
    let address = match v["addresses"].as_array() {
        Some(list) => list.iter().filter_map(|a| a.as_str()).collect::<Vec<_>>().join(","),
        None => v["address"].as_str().unwrap_or_default().trim().to_string(),
    };
    let pcr0 = v["pcr0"].as_str().unwrap_or_default().trim().to_lowercase();
    (!address.is_empty() && pcr0.len() == 96).then_some((address, pcr0)).or_else(baked)
}

/// The first door — what a single address used to be: for the route display and for
/// keeping our own gateway out of the entry choice.
pub fn enclave_door() -> Result<String, String> {
    enclave_address().map(|a| a.split(',').next().unwrap_or_default().to_string())
}

/// Every door, comma-separated, in the order they should be tried.
pub fn enclave_address() -> Result<String, String> {
    if cfg!(debug_assertions) {
        if let Ok(a) = std::env::var("TOKUMAI_ENCLAVE") {
            return Ok(a.trim().to_string());
        }
        if let Some((address, _)) = probe() {
            return Ok(address);
        }
        return std::fs::read_to_string(dev_data().join("nym-address"))
            .map(|a| a.trim().to_string())
            .map_err(|_| "no enclave to talk to — start `tokumai-enclave-dev --mix`, or a probe with `deploy/aws/probe.sh`".to_string());
    }
    RELEASE_ENCLAVE.map(str::to_string).ok_or_else(|| "no tokumai enclave has been published for this version yet".into())
}

pub fn policy() -> Result<Policy, String> {
    // A real enclave, named by its image: no simulator accepted.
    if let Some(pcr0) = std::env::var("TOKUMAI_PCR0").ok().filter(|p| !p.trim().is_empty()) {
        return Ok(Policy { measurements: vec![pcr0.trim().to_lowercase()], simulated_root: None, simulated_any_measurement: false });
    }
    if cfg!(debug_assertions) {
        if let Some((_, pcr0)) = probe() {
            return Ok(Policy { measurements: vec![pcr0], simulated_root: None, simulated_any_measurement: false });
        }
        let root: [u8; 32] = std::fs::read(dev_data().join("sim-root.key"))
            .ok()
            .and_then(|b| b.try_into().ok())
            .ok_or("no simulator key in dev-data — start `tokumai-enclave-dev --mix` first")?;
        return Ok(Policy { measurements: vec![], simulated_root: Some(tokumai_attest::sim::root_public(&root)), simulated_any_measurement: true });
    }
    Ok(Policy { measurements: RELEASE_MEASUREMENTS.iter().map(|m| m.to_string()).collect(), simulated_root: None, simulated_any_measurement: false })
}
