// SLATE v2 quick capture + clarification Q&A view — managed by Notario:
//   * Auto-fills clipboard text or screenshot on open (hash-deduplicated in Rust).
//   * Picks Inbox (default, zero GPU) or an Antigravity project/conversation.
//   * On Enter, folds immediately; Notario appears dynamically in the notch and
//     overview pill while notes are refining (`queued`/`processing`) or waiting
//     for clarification (`needs_clarification`), and disappears when idle.

import { h, svg, clear } from "./dom";
import { ICONS } from "./icons";
import {
  Bridge, onEvent,
  type SlateConversation, type SlateNote, type SlateTargets,
} from "../core/bridge";
import { Sound } from "../core/sound";
import { State, type PillBadge } from "../core/state";
import type { BotStateName } from "../core/layout";
import type { ViewActions, ViewHost } from "./views";
import { t, tl } from "../i18n/i18n";

export const NOTARIO_PILL_ID = "integration_notario";

interface TargetChoice {
  id: string | null;
  label: string;
  group: string | null;
}

const inboxChoice = (): TargetChoice => ({ id: null, label: t("Inbox"), group: null });

const WASH_CLARIFY = "rgba(245,158,11,0.55)";
const PH_CAPTURE = "SLATE — Enter para enviar, Ctrl+V para captura…";
const PH_CLARIFY = "Responde aquí — Enter para enviar…";

function hexToRgba(hex: string, alpha: number): string {
  const clean = hex.trim().replace(/^#/, "");
  const full = clean.length === 3
    ? clean.split("").map((c) => c + c).join("")
    : clean;
  if (!/^[0-9a-fA-F]{6}$/.test(full)) return `rgba(139,92,246,${alpha})`;
  const r = parseInt(full.slice(0, 2), 16);
  const g = parseInt(full.slice(2, 4), 16);
  const b = parseInt(full.slice(4, 6), 16);
  return `rgba(${r},${g},${b},${alpha})`;
}

interface SlateSseEvent {
  event: string;
  data?: SlateNote & {
    note_id?: string;
    status?: string;
    note?: SlateNote & { status?: string };
  };
}

export function buildSlate(actions: ViewActions): ViewHost {
  const statusDot = h("i", { class: "model-dot slate-dot" });
  const targetName = h("span", { class: "model-name", text: tl("Inbox") });
  const targetBtn = h(
    "button",
    { class: "model-btn slate-target-btn", title: "SLATE" },
    statusDot,
    targetName,
    svg(ICONS.chevronUpDown, 9, { stroke: 2 }),
  );
  const statusNote = h("span", { class: "slate-status" });
  const topRow = h("div", { class: "slate-top" }, targetBtn, statusNote);

  const pickerList = h("div", { class: "picker-list" });
  const pickerEl = h("div", { class: "picker slate-picker" }, pickerList);

  const previewImg = h("img", { class: "slate-thumb-img", alt: "" }) as HTMLImageElement;
  const previewClear = h(
    "button",
    { class: "slate-thumb-clear", title: tl("Cancel") },
    svg(ICONS.xmark, 10),
  );
  const previewWrap = h("div", { class: "slate-thumb" }, previewImg, previewClear);

  const clarifyBadge = h("span", { class: "slate-clarify-badge", text: "SLATE · Aclaración" });
  const clarifyTitle = h("span", { class: "slate-clarify-title" });
  const clarifyBack = h("button", { class: "slate-clarify-skip slate-clarify-back", type: "button", text: "←" });
  const clarifySkip = h("button", { class: "slate-clarify-skip", type: "button", text: "Luego" });
  const clarifyHead = h("div", { class: "slate-clarify-head" }, clarifyBadge, clarifyTitle, clarifyBack, clarifySkip);
  const clarifyRaw = h("div", { class: "slate-clarify-raw" });
  const clarifyQuestion = h("div", { class: "slate-clarify-q" });
  const clarifyBox = h("div", { class: "slate-clarify" }, clarifyHead, clarifyRaw, clarifyQuestion);

  const input = h("textarea", {
    class: "chat-input slate-input",
    rows: "2",
    placeholder: PH_CAPTURE,
    spellcheck: "false",
  }) as HTMLTextAreaElement;
  const sendBtn = h("button", { class: "send-btn", title: tl("Send") }, svg(ICONS.arrowUp, 11));
  const bar = h("div", { class: "chat-bar slate-bar" }, input, sendBtn);

  const body = h("div", { class: "chat-body slate-body" }, topRow, pickerEl, previewWrap, clarifyBox, bar);
  const cardEl = h("div", { class: "card wash chat-card slate-card" }, body);
  cardEl.style.setProperty("--wash", hexToRgba(State.pillColorFor(NOTARIO_PILL_ID), 0.52));
  const el = h("div", { class: "view" }, cardEl);

  let pickerOpen = false;
  let sending = false;
  let selected: TargetChoice = inboxChoice();
  let imageDataUrl: string | null = null;
  let pendingClipHash: string | null = null;
  let targets: SlateTargets | null = null;
  const refiningIds = new Set<string>();
  const clarifyQueue: SlateNote[] = [];
  const dismissedClarifyIds = new Set<string>();
  let activeClarify: SlateNote | null = null;
  let clarifyStep = 0;
  let clarifyAnswers: string[] = [];
  let thinkingFallback: number | null = null;
  let flashMood: "happy" | "error" | null = null;
  let flashTimer: number | null = null;

  function setStatus(text: string, isError = false) {
    statusNote.textContent = text;
    statusNote.classList.toggle("is-error", isError);
  }

  function setImage(dataUrl: string | null, clipHash: string | null = null) {
    imageDataUrl = dataUrl;
    if (clipHash !== null) pendingClipHash = clipHash;
    if (dataUrl) {
      previewImg.src = dataUrl;
      previewWrap.classList.add("on");
    } else {
      previewImg.removeAttribute("src");
      previewWrap.classList.remove("on");
    }
  }

  function updateTargetButton() {
    targetName.textContent = selected.group ? `${selected.group} · ${selected.label}` : selected.label;
    targetBtn.classList.toggle("open", pickerOpen);
  }

  function resetClarifyDraft(note: SlateNote | null) {
    activeClarify = note;
    clarifyStep = 0;
    clarifyAnswers = note?.ai_questions?.map(() => "") ?? [];
  }

  function captureWash(): string {
    return hexToRgba(State.pillColorFor(NOTARIO_PILL_ID), 0.52);
  }

  function syncMode() {
    if (activeClarify) {
      if (pickerOpen) closePicker();
      cardEl.style.setProperty("--wash", WASH_CLARIFY);
      body.classList.add("clarifying");
      const questions = (activeClarify.ai_questions ?? []).map((q) => q.trim()).filter(Boolean);
      const total = Math.max(questions.length, 1);
      if (clarifyStep >= total) clarifyStep = total - 1;
      const qLabel = total > 1 ? `SLATE · ${clarifyStep + 1}/${total}` : "SLATE · Aclaración";
      clarifyBadge.textContent = clarifyQueue.length > 1
        ? `${qLabel} · +${clarifyQueue.length - 1}`
        : qLabel;
      const label = (activeClarify.ai_short_title || activeClarify.raw_content || "").trim();
      clarifyTitle.textContent = label.length > 56 ? `${label.slice(0, 55)}…` : label;
      clarifyBack.classList.toggle("on", clarifyStep > 0);

      const raw = (activeClarify.raw_content || "").trim().replace(/\s+/g, " ");
      clarifyRaw.textContent = raw;
      clarifyRaw.classList.toggle("empty", !raw);

      const currentQ = questions[clarifyStep] ?? "";
      clarifyQuestion.textContent = total > 1 ? `${clarifyStep + 1}. ${currentQ}` : currentQ;

      input.placeholder = clarifyStep < total - 1
        ? `Respuesta ${clarifyStep + 1}/${total} — Enter para siguiente…`
        : total > 1
          ? `Respuesta ${clarifyStep + 1}/${total} — Enter para enviar…`
          : PH_CLARIFY;
    } else {
      cardEl.style.setProperty("--wash", captureWash());
      body.classList.remove("clarifying");
      clarifyBack.classList.remove("on");
      input.placeholder = PH_CAPTURE;
    }
  }

  function flashNotario(mood: "happy" | "error") {
    if (flashTimer != null) window.clearTimeout(flashTimer);
    flashMood = mood;
    syncNotarioState();
    flashTimer = window.setTimeout(() => {
      flashTimer = null;
      flashMood = null;
      syncNotarioState();
    }, 2400);
  }

  function syncNotarioState() {
    const pendingCount = clarifyQueue.length;
    const refiningCount = refiningIds.size;
    const active = Boolean(activeClarify || pendingCount > 0 || refiningCount > 0 || flashMood !== null);

    if (!active) {
      State.removeTask(NOTARIO_PILL_ID);
      return;
    }

    // Appear dynamically in State.tasks only while SLATE has active work
    // (or stays idle if permanently toggled on in Settings → Integrations).
    const task = State.upsertDynamicIntegration(NOTARIO_PILL_ID);
    if (!task) return;

    let state: BotStateName = "idle";
    let badge: PillBadge | null = null;
    let stepText = "";
    if (activeClarify || pendingCount > 0) {
      state = "question";
      badge = "approval";
      stepText = pendingCount === 1
        ? "1 nota por aclarar"
        : `${Math.max(pendingCount, 1)} notas por aclarar`;
    } else if (refiningCount > 0) {
      state = "thinking";
      stepText = refiningCount === 1
        ? "Procesando 1 nota…"
        : `Procesando ${refiningCount} notas…`;
    } else if (flashMood === "happy") {
      state = "finished";
      badge = "finished";
      stepText = "Nota lista";
    } else if (flashMood === "error") {
      state = "error";
      badge = "error";
      stepText = "Error en SLATE";
    }

    if (stepText && task.steps[task.steps.length - 1] !== stepText) {
      State.appendStep(NOTARIO_PILL_ID, stepText);
    }
    if (task.state !== state) State.updateTask(NOTARIO_PILL_ID, state);
    if ((task.pillBadge ?? null) !== badge) State.setPillBadge(NOTARIO_PILL_ID, badge);
  }

  function armThinkingFallback() {
    if (thinkingFallback != null) window.clearTimeout(thinkingFallback);
    // Safety cap so Notario never stays stuck thinking if SLATE closes mid-refine.
    thinkingFallback = window.setTimeout(() => {
      thinkingFallback = null;
      refiningIds.clear();
      syncNotarioState();
    }, 180_000);
  }

  function clearThinkingFallback() {
    if (thinkingFallback != null) {
      window.clearTimeout(thinkingFallback);
      thinkingFallback = null;
    }
  }

  function removeFromClarifyQueue(id: string) {
    const idx = clarifyQueue.findIndex((n) => n.id === id);
    if (idx !== -1) clarifyQueue.splice(idx, 1);
    if (activeClarify?.id === id) {
      resetClarifyDraft(clarifyQueue[0] ?? null);
      syncMode();
    }
  }

  function enqueueClarification(note: SlateNote, popNow: boolean) {
    if (!note.id || !note.ai_questions?.length) return;
    refiningIds.delete(note.id);
    if (refiningIds.size === 0) clearThinkingFallback();

    const idx = clarifyQueue.findIndex((n) => n.id === note.id);
    if (idx !== -1) clarifyQueue[idx] = note;
    else clarifyQueue.push(note);

    if (!activeClarify) {
      resetClarifyDraft(note);
    } else if (activeClarify.id === note.id) {
      const sameLen = (activeClarify.ai_questions?.length ?? 0) === (note.ai_questions?.length ?? 0);
      activeClarify = note;
      if (!sameLen) resetClarifyDraft(note);
    }
    syncMode();
    syncNotarioState();

    if (popNow && !State.paused && !State.pendingApproval) {
      Sound.play("blip");
      actions.alertSlate();
    }
  }

  async function hydratePendingClarifications() {
    try {
      const res = await Bridge.slatePendingClarifications();
      const notes = res?.notes ?? [];
      let addedClarify = false;
      let addedRefining = false;
      for (const note of notes) {
        const st = (note.ai_status ?? "").toLowerCase();
        if (st === "needs_clarification") {
          if (!note.ai_questions?.length) continue;
          if (dismissedClarifyIds.has(note.id)) continue;
          const had = clarifyQueue.some((n) => n.id === note.id);
          enqueueClarification(note, false);
          if (!had) addedClarify = true;
        } else if ((st === "queued" || st === "processing") && note.id) {
          refiningIds.add(note.id);
          addedRefining = true;
        }
      }
      if (addedRefining) {
        armThinkingFallback();
        syncNotarioState();
      }
      if (addedClarify && activeClarify && !State.paused && !State.pendingApproval) {
        Sound.play("blip");
        actions.alertSlate();
      }
    } catch {
      // SLATE offline — ignore silently until SSE connects.
    }
  }

  function renderTargets() {
    clear(pickerList);
    const accent = State.pillColorFor(NOTARIO_PILL_ID);
    const addRow = (choice: TargetChoice) => {
      const on = choice.id === selected.id;
      const row = h(
        "button",
        { class: on ? "picker-model on" : "picker-model", style: `--accent:${accent}`, title: choice.label },
        h("span", { class: "picker-model-name", text: choice.label }),
        on ? svg(ICONS.check, 11, { stroke: 2.2 }) : null,
      );
      row.addEventListener("click", () => {
        selected = choice;
        Sound.play("blip");
        closePicker();
        updateTargetButton();
        input.focus();
      });
      pickerList.append(row);
    };

    addRow(inboxChoice());

    if (!targets) {
      pickerList.append(h("div", { class: "picker-status", text: "SLATE offline" }));
      return;
    }

    for (const proj of targets.projects ?? []) {
      if (!proj.conversations?.length) continue;
      pickerList.append(h("div", { class: "slate-group", text: proj.name }));
      for (const conv of proj.conversations) {
        addRow({ id: conv.id, label: conv.title || conv.id, group: proj.name });
      }
    }

    if (targets.orphans?.length) {
      pickerList.append(h("div", { class: "slate-group", text: "Sin proyecto" }));
      for (const conv of targets.orphans as SlateConversation[]) {
        addRow({ id: conv.id, label: conv.title || conv.id, group: null });
      }
    }
  }

  function openPicker() {
    pickerOpen = true;
    body.classList.add("picking");
    updateTargetButton();
    renderTargets();
    void refreshTargets();
  }

  function closePicker() {
    pickerOpen = false;
    body.classList.remove("picking");
    updateTargetButton();
  }

  async function refreshHealthAndTargets() {
    try {
      const hRes = await Bridge.slateHealth();
      statusDot.style.background = hRes?.ok ? "#22C55E" : "#F4505E";
      if (!hRes?.ok) setStatus("SLATE offline", true);
      else if (statusNote.classList.contains("is-error")) setStatus("");
    } catch {
      statusDot.style.background = "#F4505E";
      setStatus("SLATE offline", true);
    }
    await refreshTargets();
  }

  async function refreshTargets() {
    try {
      targets = await Bridge.slateTargets();
      if (pickerOpen) renderTargets();
    } catch {
      // Keep last known targets if SLATE is momentarily unreachable.
    }
  }

  async function autoFillClipboard() {
    if (activeClarify || input.value.trim() || imageDataUrl) return;
    try {
      const clip = await Bridge.slateInspectClipboard();
      if (!clip || clip.kind === "empty") return;
      if (clip.kind === "image" && !imageDataUrl) {
        setImage(clip.data_url, clip.hash);
      } else if (clip.kind === "text" && !input.value.trim()) {
        input.value = clip.text;
        pendingClipHash = clip.hash;
        input.setSelectionRange(input.value.length, input.value.length);
      }
    } catch {
      // Clipboard unavailable — ignore silently.
    }
  }

  function dismissActiveClarify() {
    if (activeClarify) {
      dismissedClarifyIds.add(activeClarify.id);
      removeFromClarifyQueue(activeClarify.id);
      syncNotarioState();
    }
    actions.holdOpen(false);
    actions.collapse();
  }

  void onEvent<boolean>("slate-connected", () => {
    statusDot.style.background = "#22C55E";
    if (statusNote.classList.contains("is-error")) setStatus("");
    void hydratePendingClarifications();
  });

  void onEvent<SlateSseEvent>("slate-event", (ev) => {
    if (!ev || ev.event !== "note-updated") return;
    const note = ev.data?.note ?? ev.data;
    const id = note?.id ?? ev.data?.note_id;
    const st = (note?.ai_status ?? note?.status ?? "").toLowerCase();

    if (st === "needs_clarification" && id && note?.ai_questions?.length) {
      dismissedClarifyIds.delete(id);
      enqueueClarification(note as SlateNote, true);
      return;
    }

    if (st === "queued" || st === "processing") {
      if (id) {
        if (clarifyQueue.some((n) => n.id === id)) removeFromClarifyQueue(id);
        refiningIds.add(id);
        armThinkingFallback();
        syncNotarioState();
      }
      return;
    }

    if (st === "ready" || st === "done" || st === "completed" || st === "refined") {
      if (id) removeFromClarifyQueue(id);
      const wasTracked = id ? refiningIds.delete(id) : refiningIds.size > 0;
      if (refiningIds.size === 0) clearThinkingFallback();
      if (wasTracked && refiningIds.size === 0) {
        Sound.play("finish");
        flashNotario("happy");
      } else {
        syncNotarioState();
      }
      return;
    }

    if (st === "error" || st.startsWith("fail")) {
      if (id) removeFromClarifyQueue(id);
      const wasTracked = id ? refiningIds.delete(id) : refiningIds.size > 0;
      if (refiningIds.size === 0) clearThinkingFallback();
      if (wasTracked) {
        Sound.play("error");
        flashNotario("error");
      } else {
        syncNotarioState();
      }
    }
  });

  // Check once on startup in case SSE connected before the webview mounted.
  void hydratePendingClarifications();

  async function submit() {
    const content = input.value.trim();
    if (sending) return;

    if (activeClarify) {
      if (!content) return;
      const targetNote = activeClarify;
      const questions = (targetNote.ai_questions ?? []).map((q) => q.trim()).filter(Boolean);
      const total = Math.max(questions.length, 1);
      clarifyAnswers[clarifyStep] = content;

      if (clarifyStep < total - 1) {
        clarifyStep += 1;
        input.value = clarifyAnswers[clarifyStep] ?? "";
        Sound.play("blip");
        syncMode();
        input.focus();
        return;
      }

      const finalAnswers = clarifyAnswers.slice(0, total);
      sending = true;
      sendBtn.setAttribute("disabled", "true");
      Sound.play("send");
      try {
        await Bridge.slateAnswer(targetNote.id, { answers: finalAnswers });
        input.value = "";
        dismissedClarifyIds.delete(targetNote.id);
        removeFromClarifyQueue(targetNote.id);
        refiningIds.add(targetNote.id);
        armThinkingFallback();
        syncNotarioState();
        if (activeClarify) {
          input.focus();
        } else {
          actions.holdOpen(false);
          actions.collapse();
        }
      } catch (err) {
        Sound.play("error");
        setStatus(String(err).replace(/^Error:\s*/, ""), true);
      } finally {
        sending = false;
        sendBtn.removeAttribute("disabled");
      }
      return;
    }

    if (!content && !imageDataUrl) return;
    if (pickerOpen) closePicker();
    sending = true;
    sendBtn.setAttribute("disabled", "true");
    setStatus("");
    Sound.play("send");

    const convId = selected.id;
    const img = imageDataUrl;
    const clipHash = pendingClipHash;

    try {
      const res = await Bridge.slateIngest({
        content: content || null,
        imageBase64: img,
        conversationId: convId,
        clipHash,
      });
      input.value = "";
      setImage(null, null);
      pendingClipHash = null;
      actions.holdOpen(false);

      if (convId) {
        const noteId = res?.note?.id;
        if (noteId) refiningIds.add(noteId);
        armThinkingFallback();
        syncNotarioState();
      } else {
        Sound.play("approve");
      }
      actions.collapse();
    } catch (err) {
      Sound.play("error");
      setStatus(String(err).replace(/^Error:\s*/, ""), true);
    } finally {
      sending = false;
      sendBtn.removeAttribute("disabled");
    }
  }

  targetBtn.addEventListener("click", () => {
    if (sending || activeClarify) return;
    if (pickerOpen) closePicker();
    else openPicker();
  });

  previewClear.addEventListener("click", () => {
    setImage(null, null);
    input.focus();
  });

  function stepBackClarify() {
    if (!activeClarify || clarifyStep <= 0 || sending) return;
    clarifyAnswers[clarifyStep] = input.value.trim();
    clarifyStep -= 1;
    input.value = clarifyAnswers[clarifyStep] ?? "";
    Sound.play("blip");
    syncMode();
    input.focus();
  }

  clarifyBack.addEventListener("click", () => stepBackClarify());

  clarifySkip.addEventListener("click", () => {
    if (sending) return;
    dismissActiveClarify();
  });

  sendBtn.addEventListener("click", () => void submit());

  input.addEventListener("paste", (e: Event) => {
    if (activeClarify) return;
    const ce = e as ClipboardEvent;
    const items = ce.clipboardData?.items;
    if (!items) return;
    for (const item of Array.from(items)) {
      if (!item.type.startsWith("image/")) continue;
      const file = item.getAsFile();
      if (!file) continue;
      ce.preventDefault();
      const reader = new FileReader();
      reader.onload = () => {
        if (typeof reader.result === "string") setImage(reader.result, null);
      };
      reader.readAsDataURL(file);
      return;
    }
  });

  input.addEventListener("keydown", (e: Event) => {
    const ke = e as KeyboardEvent;
    if (ke.key === "Enter" && !ke.shiftKey) {
      ke.preventDefault();
      void submit();
    } else if (ke.key === "Tab" && ke.shiftKey && activeClarify && clarifyStep > 0) {
      ke.preventDefault();
      stepBackClarify();
    } else if (ke.key === "Escape") {
      if (pickerOpen) {
        ke.preventDefault();
        closePicker();
      } else if (activeClarify) {
        ke.preventDefault();
        dismissActiveClarify();
      } else {
        actions.holdOpen(false);
        actions.collapse();
      }
    }
    ke.stopPropagation();
  });

  input.addEventListener("focus", () => {
    if (State.mode === "expanded" && State.view === "prompt") actions.holdOpen(true);
  });

  window.addEventListener("blur", () => {
    if (State.view === "prompt") actions.holdOpen(false);
  });

  return {
    el,
    sync() {
      if (State.view !== "prompt" && pickerOpen) closePicker();
      syncMode();
      updateTargetButton();
      input.disabled = sending;
    },
    focus() {
      actions.holdOpen(true);
      syncMode();
      if (!activeClarify) {
        void refreshHealthAndTargets();
        void autoFillClipboard();
      }
      input.focus();
    },
  };
}
