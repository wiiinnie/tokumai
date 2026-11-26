//! The commercial and safety constants the enclave enforces. They are compiled into the
//! image, so they are part of what the attestation covers: the operator cannot quietly raise
//! a price or loosen a limit without shipping a new, published measurement. The price list
//! itself is `pricing.json` at the repository root, embedded the same way.
//!
//! (The first server read the margin and most limits from its environment, which the
//! operator controls — the reason "a signed price list" was on its to-do list. Attestation
//! is that signature.)

/// What we charge over the provider's price. One figure for every model and every rail.
pub const MARGIN: f64 = 1.15;
/// A request that reached a provider costs at least this much (TOKU).
pub const MIN_CHARGE_TOKU: u64 = 1;
/// The price list, as published with this image.
pub const PRICING_JSON: &str = include_str!("../../../pricing.json");

/// Visible-answer budget when the app names none, and the hard cap on what it may name.
pub const DEFAULT_MAX_TOKENS: u64 = 4096;
pub const MAX_OUTPUT_TOKENS: u64 = 131_072;
/// Thinking budget when the app names none, and the cap (reached by OpenAI's "high").
pub const DEFAULT_THINKING: u64 = 2048;
pub const MAX_THINKING: u64 = 16_384;
/// The shortest answer worth giving when the balance does not cover the longest one: below
/// this the question is refused rather than answered with a stub.
pub const MIN_ANSWER_TOKENS: u64 = 256;

/// Bounds on one chat request: bytes (inline images are base64) and messages.
pub const MAX_REQUEST_BYTES: usize = 48 * 1024 * 1024;
const _: () = assert!(MAX_REQUEST_BYTES <= tokumai_proto::frames::MAX_MESSAGE);
pub const MAX_MESSAGES: usize = 2_000;
/// Attachments the providers actually read; anything else is refused before it is sent.
/// (Audit 2026-09-21, M4: Gemini forwarded any type inline, audio and video included, and
/// a 4,096-token guess per attachment reserved a fraction of what they cost.)
pub const ATTACHMENT_TYPES: &[&str] = &["image/png", "image/jpeg", "image/webp", "image/gif", "application/pdf"];
/// Largest single attachment, decoded.
pub const MAX_ATTACHMENT_BYTES: usize = 10 * 1024 * 1024;
/// Input tokens an image can cost at most (a high-detail picture on either provider).
pub const IMAGE_INPUT_TOKENS: u64 = 1_600;
/// What a page of a PDF costs in input tokens, at the provider that charges most per page
/// (Gemini: 258 a page, whatever is on it), rounded up. The reserve is per page, not per
/// byte: a thousand near-empty pages weigh fifty kilobytes and cost a quarter million
/// tokens (audit M5).
pub const PDF_PAGE_TOKENS: u64 = 300;
/// The most pages one request may carry, over all its PDFs, and the most attachments.
pub const MAX_PDF_PAGES: u64 = 400;
pub const MAX_ATTACHMENTS: usize = 16;

/// Web search while answering ("live"): at most this many queries per turn are reserved,
/// each at the provider's price.
pub const MAX_SEARCH_QUERIES: u64 = 10;
pub const GEMINI_USD_PER_QUERY: f64 = 0.014;
pub const OPENAI_USD_PER_QUERY: f64 = 0.01;

/// Declines (moderation or the provider's own policy) an account may collect per UTC day at
/// one provider before that provider refuses it until tomorrow.
pub const STRIKES_PER_DAY: u32 = 3;

/// The decline from which the answer also says how many are left before the provider
/// closes. The first one carries its reason and nothing else: a single mis-fire should read
/// as an accident, not as a warning to a paying customer.
pub const STRIKE_WARN_FROM: u32 = 2;

/// Google's own safety filters, switched on deliberately.
///
/// Without `safetySettings` the adjustable filters on Gemini 2.5 and 3 are **off** — Google
/// ships them off and lets through everything but the core harms it never allows (child
/// safety) — so leaving this out does not mean "Google's default", it means no filter on
/// that side at all. Until 2026-09-24 the only gate in front of a Gemini question was
/// OpenAI's moderation endpoint, which also meant every Gemini user's question was sent to
/// OpenAI. Now each provider filters its own traffic and nobody else sees it.
///
/// `BLOCK_ONLY_HIGH` for three of the four, because the model refuses on its own (which is
/// why Google ships the filters off) and an over-eager filter costs the person a strike
/// towards a day's lockout. The people this product is for ask about security, medicine and
/// self-defence, and a middle threshold is known to trip on exactly those. Sexually
/// explicit is stricter for a reason that has nothing to do with the content: App Review is
/// a third party with its own rules, and an app that can be made to draw explicit pictures
/// loses the iOS route altogether.
pub const GEMINI_SAFETY: [(&str, &str); 4] = [
    ("HARM_CATEGORY_HARASSMENT", "BLOCK_ONLY_HIGH"),
    ("HARM_CATEGORY_HATE_SPEECH", "BLOCK_ONLY_HIGH"),
    ("HARM_CATEGORY_DANGEROUS_CONTENT", "BLOCK_ONLY_HIGH"),
    ("HARM_CATEGORY_SEXUALLY_EXPLICIT", "BLOCK_MEDIUM_AND_ABOVE"),
];

/// The App Store: the app's bundle id and product ids. Compiled in, like everything that
/// decides what a purchase is.
pub const APPLE_BUNDLE_ID: &str = "com.tokumai.app";
/// Plans: `<prefix><euro>`, `.year` appended for the yearly version.
pub const APPLE_PLAN_PREFIX: &str = "com.tokumai.app.plan.";
/// Prepaid credit: `<prefix><amount>`.
pub const APPLE_CREDIT_PREFIX: &str = "com.tokumai.app.credit.";
/// Prepaid tiles on the App Store. Amounts to be settled with the prepaid prices (3 years).
pub const APPLE_CREDIT_TILES: &[u32] = &[10, 20, 50];
/// Sandbox purchases (TestFlight, Xcode) count only in a development build, or an image
/// built with the `apple-sandbox` feature — which has its own, published measurement. A
/// production image can never be talked into accepting them.
pub const APPLE_SANDBOX: bool = cfg!(any(debug_assertions, feature = "apple-sandbox"));

/// The models offered, in the order the app shows them. Anything else is refused, priced
/// or not (a floating alias like `gemini-flash-latest` is priced but not offered: Google
/// repoints it without notice). Each must also be priced in `pricing.json`.
pub const OFFERED_MODELS: &[&str] = &[
    "gemini-3.6-flash",
    "gemini-3.5-flash",
    "gemini-3.5-flash-lite",
    "gemini-3.1-flash-lite",
    "gpt-5.6-luna",
    "gpt-5.6-terra",
    "gemini-3.1-flash-image",
    "gemini-3.1-flash-lite-image",
    "gemini-2.5-flash-image",
];

/// How long OpenAI keeps API inputs for abuse monitoring (its standard terms; 0 would need
/// Zero Data Retention). Shown to the user next to the model.
pub const OPENAI_RETENTION_DAYS: u32 = 30;

// ---- support (`support`) ---------------------------------------------------------------

/// One message of a report, its subject, the diagnostics, and how many messages a thread holds.
pub const SUPPORT_MAX_TEXT: usize = 4000;
pub const SUPPORT_MAX_SUBJECT: usize = 200;
pub const SUPPORT_MAX_DIAG: usize = 2000;
pub const SUPPORT_MAX_MSGS: usize = 40;
/// One screenshot per report, at most this large (the app scales it down to fit).
pub const SUPPORT_MAX_SHOT_BYTES: usize = 220 * 1024;
/// Every screenshot together; past it a report is kept without its picture.
pub const SUPPORT_TOTAL_SHOT_BYTES: u64 = 100 * 1024 * 1024;
/// A report has nobody behind it, so these two are what keeps one sender from filling the book.
pub const SUPPORT_MAX_PER_HOUR: u64 = 30;
pub const SUPPORT_MAX_THREADS: u64 = 2000;
/// A closed thread is kept this long, any thread this long after its last message.
pub const SUPPORT_KEEP_CLOSED_MS: u64 = 30 * 86_400_000;
pub const SUPPORT_KEEP_MS: u64 = 180 * 86_400_000;

// ---- the Memory Palace (`palace`, `memory`) --------------------------------------------

/// One blob at most (a file of facts is a few kilobytes; this is generous).
pub const PALACE_MAX_BLOB_BYTES: usize = 256 * 1024;
/// One namespace at most, all blobs together, and how many blobs.
pub const PALACE_MAX_BYTES: u64 = 2 * 1024 * 1024;
pub const PALACE_MAX_BLOBS: u64 = 512;
/// Every namespace together: the palace lives in the book, and the book on a 4 GiB volume.
pub const PALACE_TOTAL_BYTES: u64 = 1024 * 1024 * 1024;
/// Blobs one `get` may ask for.
pub const PALACE_MAX_GET: usize = 64;
/// `read_memory` calls the model may make for one question; after that the tool is not
/// offered and the model has to answer with what it has.
pub const MEMORY_READS_PER_TURN: usize = 3;
/// What one `read_memory` result may carry.
pub const MEMORY_RESULT_BYTES: usize = 16 * 1024;
/// The index sent with a question: entries, and the length of a title and a description.
pub const MEMORY_INDEX_ENTRIES: usize = 64;
pub const MEMORY_TITLE_CHARS: usize = 80;
pub const MEMORY_DESCRIPTION_CHARS: usize = 240;
/// Gemini with search on and the palace offered: Google does not take its own search and
/// a function in one request, so search becomes a function the enclave carries out
/// (`gemini::web_search`). Rounds of it per question, what one search may bring back, and
/// how long its own answer may be (thinking included).
pub const GEMINI_SEARCH_ROUNDS: usize = 3;
pub const GEMINI_SEARCH_RESULT_CHARS: usize = 6000;
pub const GEMINI_SEARCH_ANSWER_TOKENS: u64 = 4096;
