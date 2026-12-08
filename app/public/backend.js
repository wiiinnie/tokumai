// ---------------------------------------------------------------------------
// backend.js — the interface's ONE connection to the app's Rust side.
//
// Every call is a Tauri command (src-tauri/src/lib.rs). There is no browser backend: the
// app talks to the enclave only through tokumai_client (attested, over the mixnet), and a
// page in a browser has no business holding a recovery phrase.
//
// What is NOT here any more, on purpose: coins, invoices, vouchers, the faucet, coin
// returns, the purchase client, chunked uploads. The balance is on the account, inside the
// enclave; attachments travel inside the chat request (the mixnet framing splits it).
// ---------------------------------------------------------------------------

/** The Tauri invoke fn if we're running inside the app, else null. */
export function tauriInvoke() {
  if (typeof window === "undefined") return null;
  const t = window.__TAURI__;
  if (t && (t.core?.invoke || t.invoke)) return t.core?.invoke || t.invoke;
  const i = window.__TAURI_INTERNALS__;
  return i?.invoke ?? null;
}

export const isTauri = () => tauriInvoke() != null;

function invoke(cmd, args) {
  const inv = tauriInvoke();
  if (!inv) return Promise.reject(new Error("tokumai runs as an app — open it from the app, not in a browser"));
  return inv(cmd, args);
}

function listen(name, cb) {
  const ev = window.__TAURI__ && window.__TAURI__.event;
  if (ev && ev.listen) return ev.listen(name, (e) => { try { cb(e.payload); } catch (_) {} });
  return Promise.resolve(() => {});
}

export const Backend = {
  // ---- state and account
  state: () => invoke("state"),
  localState: () => invoke("local_state"),
  accountNew: (force) => invoke("account_new", { force: !!force }),
  accountReveal: () => invoke("account_reveal"),
  accountRestore: (mnemonic) => invoke("account_restore", { mnemonic }),
  accountDelete: () => invoke("account_delete"),
  accountMigrateQr: () => invoke("account_migrate_qr"),
  phraseCheckStart: () => invoke("phrase_check_start"),
  phraseCheckVerify: (positions, words) => invoke("phrase_check_verify", { positions, words }),
  phraseBackupGet: () => invoke("phrase_backup_get"),

  // ---- plans (card, via Stripe; the App Store comes with the iPhone app)
  planLadder: () => invoke("plan_ladder"),
  // consent = { version, immediateStart, waiverAck } — the enclave refuses without it.
  planCheckout: (tier, yearly, consent) => invoke("plan_checkout", { tier, yearly: !!yearly, consent }),
  planPoll: () => invoke("plan_poll"),
  planChange: (tier, yearly) => invoke("plan_change", { tier, yearly: !!yearly }),
  planForget: () => invoke("plan_forget"),

  // ---- plans bought through the App Store (iOS; elsewhere these refuse politely)
  // What is on sale, priced by the App Store in the reader's own currency.
  iapOffers: () => invoke("iap_offers"),
  // Apple's sheet, then the enclave, then the acknowledgement to Apple — in that order,
  // so a crash in the middle costs nobody anything.
  iapBuy: (productId) => invoke("iap_buy", { productId }),
  // Everything Apple still holds for this Apple ID, handed to the enclave: the live
  // subscription (a renewal never arrives as a purchase — StoreKit charges in the
  // background) and anything paid but not yet acknowledged. `restore` is the one flag that
  // may move a plan from another account to this one, so it is set for a deliberate
  // "Restore purchases" and never on a launch.
  iapSync: (restore) => invoke("iap_sync", { restore: !!restore }),

  // ---- speech to text, on this device only (voice.rs). The audio never leaves the
  // phone: Apple's / Android's on-device recogniser, forced; where there is none, the
  // microphone is not offered. What comes back is text, sent exactly as if typed.
  voiceAvailable: () => invoke("voice_available"),
  voiceStart: (lang) => invoke("voice_start", { lang: lang || "" }),
  voicePoll: () => invoke("voice_poll"),
  voiceStop: () => invoke("voice_stop"),
  voiceCancel: () => invoke("voice_cancel"),

  // ---- the route (entry gateway: never one of tokumai's — rule A1)
  mixnetRoute: () => invoke("mixnet_route"),
  listEntryGateways: () => invoke("list_entry_gateways"),
  setEntryGateway: (id) => invoke("set_entry_gateway", { id }),
  // The enclave's own front doors — one per gateway we run, all the same enclave.
  enclaveDoors: () => invoke("enclave_doors"),
  setEnclaveDoor: (address) => invoke("set_enclave_door", { address: address || null }),
  setEntryRandom: (on) => invoke("set_entry_random", { on: !!on }),
  // Rust emits mixnet-phase {step, detail} during every connect:
  // directory · keys · gateway · cover · ready · failed.
  onMixnetPhase: (cb) => listen("mixnet-phase", cb),
  // Rust emits iap-phase {step:"paid"} when the App Store has taken the payment and the
  // work over the mixnet (the note, the month) begins.
  onIapPhase: (cb) => listen("iap-phase", cb),
  // Settings → Network & privacy: the speed/anonymity trade-off (Nym's defaults otherwise).
  setMixnetPerf: (coverMs, mixMs, sendMs, continuous) => invoke("set_mixnet_perf", { coverMs, mixMs, sendMs, continuous: !!continuous }),
  mixnetPing: () => invoke("mixnet_ping"),
  // The local resume log of the first app; the desktop keeps none.
  resumeStats: () => Promise.resolve({ count: 0, alive: 0, dead: 0, rebuilt: 0, longest_alive_ms: 0, shortest_dead_ms: null, log: "", path: "" }),
  appHidden: () => invoke("app_hidden"),
  appResumed: (hiddenMs, force) => invoke("app_resumed", { hiddenMs: Math.max(0, Math.round(hiddenMs || 0)), force: !!force }),
  mixnetHeartbeat: () => invoke("mixnet_heartbeat"),

  // ---- support: reports through the mixnet, named by a secret this device keeps
  supportSend: (category, subject, body, diag, image, withAccount) => invoke("support_send", { category, subject, body, diag: diag || null, image: image || null, withAccount: !!withAccount }),
  supportList: () => invoke("support_list"),
  supportDiag: (lastError) => invoke("support_diag", { lastError: lastError || null }),
  supportFetch: (id, text) => invoke("support_fetch", { id: id || null, text: text || null }),
  supportSeen: (id) => invoke("support_seen", { id }),
  supportForget: (id) => invoke("support_forget", { id }),

  // ---- the Memory Palace (palace.rs). The copy on this device is sealed under a key from
  // the phrase; the keys never come here, only the plaintext the interface shows. Every
  // request to the enclave goes over a mixnet client of its own, never the account's, and
  // each of the two Spaces is a namespace of its own there.
  palaceStatus: () => invoke("palace_status"),
  palaceSetConfig: (enabled, localOnly) => invoke("palace_set_config", { enabled: !!enabled, localOnly: !!localOnly }),
  // {spaces:[{id, title, strict, files:[{id, title, description, neverSend, lines}]}]} — General, then Confidential.
  palaceGet: () => invoke("palace_get"),
  // Changes to one Space ("general" | "confidential"). ops: [{op:"add"|"update"|"delete"|"restore"|"line.flag"|"file.update"|"file.delete", …}]
  // With `log` ({skipped:[reason…]}, the extraction's) the change is noted in the palace's log.
  palaceApply: (space, ops, log) => invoke("palace_apply", { space, ops, log: log || null }),
  // The log: {op:"undone", id} | {op:"clear"}.
  palaceLog: (op) => invoke("palace_log", { op }),
  // A new session for the palace (its two Spaces are synced minutes apart); with
  // `now`, everything at once ("Sync now").
  palaceSync: (now) => invoke("palace_sync", { now: !!now }),
  palaceWipe: () => invoke("palace_wipe"),
  palaceExport: () => invoke("palace_export"),
  palaceImport: (data) => invoke("palace_import", { data }),
  // {state, files, pending, lastSync, lastError, phase?, changes?} whenever it changes.
  onPalaceStatus: (cb) => listen("palace-status", cb),

  // ---- the chat vault (files in Rust, key in the OS keychain)
  vaultList: () => invoke("vault_list"),
  vaultLoad: (id) => invoke("vault_load", { id }),
  vaultSave: (session, updated) => invoke("vault_save", { session, updated: (typeof updated === "number" ? updated : null) }),
  vaultRemove: (id) => invoke("vault_remove", { id }),
  vaultPurgeWebdata: () => invoke("vault_purge_webdata"),

  // ---- files and links
  saveImage: (dataB64, filename, mime, lossless) => invoke("save_image", { data: dataB64, filename, mime: mime || "", lossless: !!lossless }),
  // iOS only: the native picker, because <input type=file> in a WKWebView will not
  // reopen after a cancel. `source` is "library" or "camera".
  pickImage: (source) => invoke("pick_image", { source }),
  saveFile: (dataB64, filename) => invoke("save_file", { data: dataB64, filename }),
  openExternal: (url) => invoke("open_external", { url }),
  shareText: () => Promise.reject(new Error("the share sheet is part of the phone app")),

  // ---- chat
  // One answer per question, whole: the reply is fed out in slices so it reads like a
  // stream. onPhase("sent") fires when the question leaves; the answer arriving resolves
  // the call. The reply: { text, images, cost, balance, usage, estimated }.
  cancelChat: () => invoke("cancel_chat"),
  // One answer, whole, with no phase events and nothing streamed: for the Memory Palace's
  // extraction, which runs beside the conversation and must not move its status line.
  chatRaw: (body) => invoke("chat", {
    model: body.model, messages: body.messages, maxTokens: body.maxTokens || 1024, live: false,
    thinkingBudget: (typeof body.thinkingBudget === "number" ? body.thinkingBudget : null),
    imageSize: null, lossless: false, memory: null,
  }),
  chat: async (body, { onDelta, onDone, onError, onPhase }) => {
    const unlisten = [];
    try {
      if (onPhase) unlisten.push(await listen("chat-sent", () => onPhase("sent")));
      // A long answer (a picture) arrives in pieces. The interface already knows how to
      // show that under the phase name "image"; this is where the pieces are counted.
      if (onPhase) {
        unlisten.push(await listen("reply-progress", (e) => {
          // The payload arrives as an object, but a string-shaped one would silently read
          // as zeros — which is what "0/0 chunks" looked like.
          let p = (e && e.payload) || {};
          if (typeof p === "string") { try { p = JSON.parse(p); } catch (_) { p = {}; } }
          onPhase("image", { done: p.have || 0, total: p.of || 0 });
        }));
      }
      const r = await invoke("chat", {
        model: body.model, messages: body.messages, maxTokens: body.maxTokens, live: !!body.live,
        thinkingBudget: (typeof body.thinkingBudget === "number" ? body.thinkingBudget : null),
        imageSize: (typeof body.imageSize === "string" ? body.imageSize : null),
        lossless: !!body.lossless,
        // The Memory Palace's index ({index:[{id,title,description}]}); the answer may then
        // carry `toolCalls` (read_memory) for the interface to answer.
        memory: body.memory || null,
      });
      if (onPhase) onPhase("receiving");
      if (r && r.text) {
        const text = r.text;
        const step = Math.max(24, Math.ceil(text.length / 40));
        for (let i = 0; i < text.length; i += step) {
          onDelta(text.slice(i, i + step));
          await new Promise((res) => setTimeout(res, 12));
        }
      }
      onDone(r || {});
    } catch (e) {
      onError(e && e.message ? e.message : String(e));
    } finally {
      unlisten.forEach((u) => { try { u(); } catch (_) {} });
    }
  },
};
