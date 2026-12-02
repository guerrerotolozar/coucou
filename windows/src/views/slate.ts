// SLATE v2 quick capture view — replaces the old chat view in the island's
// "prompt" slot. Uses Coucou's native card, picker and bar aesthetics:
//   * Auto-fills clipboard text or screenshot on open (hash-deduplicated in Rust).
//   * Picks Inbox (default, zero GPU) or an Antigravity project/conversation.
//   * On Enter, folds immediately; if sent to a conversation, keeps Mochi
//     "thinking" until SLATE's SSE (`slate-event` -> `note-updated`) reports done.

import { h, svg, clear } from "./dom";
import { ICONS } from "./icons";
import {
  Bridge, onEvent,
  type SlateConversation, type SlateTargets,
} from "../core/bridge";
import { Sound } from "../core/sound";
import { State } from "../core/state";
import type { ViewActions, ViewHost } from "./views";
import { t, tl } from "../i18n/i18n";

interface TargetChoice {
  id: string | null;
  label: string;
  group: string | null;
}

const inboxChoice = (): TargetChoice => ({ id: null, label: t("Inbox"), group: null });

interface SlateSseEvent {
  event: string;
  data?: {
    id?: string;
    note_id?: string;
    status?: string;
    note?: { id?: string; status?: string };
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

  const input = h("textarea", {
    class: "chat-input slate-input",
    rows: "2",
    placeholder: "SLATE — Enter para enviar, Ctrl+V para captura…",
    spellcheck: "false",
  }) as HTMLTextAreaElement;
  const sendBtn = h("button", { class: "send-btn", title: tl("Send") }, svg(ICONS.arrowUp, 11));
  const bar = h("div", { class: "chat-bar slate-bar" }, input, sendBtn);

  const body = h("div", { class: "chat-body slate-body" }, topRow, pickerEl, previewWrap, bar);
  const cardEl = h("div", { class: "card wash chat-card slate-card" }, body);
  cardEl.style.setProperty("--wash", "rgba(99,102,241,0.5)");
  const el = h("div", { class: "view" }, cardEl);

  let pickerOpen = false;
  let sending = false;
  let selected: TargetChoice = inboxChoice();
  let imageDataUrl: string | null = null;
  let pendingClipHash: string | null = null;
  let targets: SlateTargets | null = null;
  const refiningIds = new Set<string>();
  let thinkingFallback: number | null = null;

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

  function renderTargets() {
    clear(pickerList);
    const addRow = (choice: TargetChoice) => {
      const on = choice.id === selected.id;
      const row = h(
        "button",
        { class: on ? "picker-model on" : "picker-model", style: "--accent:#818CF8", title: choice.label },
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
    if (input.value.trim() || imageDataUrl) return;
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

  function finishRefining() {
    if (thinkingFallback != null) {
      window.clearTimeout(thinkingFallback);
      thinkingFallback = null;
    }
    refiningIds.clear();
    if (State.stateOverride === "thinking") {
      State.stateOverride = null;
      State.notify();
    }
    Sound.play("finish");
  }

  void onEvent<SlateSseEvent>("slate-event", (ev) => {
    if (!ev || ev.event !== "note-updated") return;
    const note = ev.data?.note ?? ev.data;
    const id = note?.id ?? ev.data?.note_id;
    const st = (note?.status ?? "").toLowerCase();
    if (!refiningIds.size) return;
    if (id && !refiningIds.has(id)) return;
    if (st === "ready" || st === "done" || st === "completed" || st === "refined" || st === "error" || st.startsWith("fail")) {
      if (id) refiningIds.delete(id);
      if (refiningIds.size === 0) finishRefining();
    }
  });

  async function submit() {
    const content = input.value.trim();
    if ((!content && !imageDataUrl) || sending) return;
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
        State.stateOverride = "thinking";
        State.notify();
        if (thinkingFallback != null) window.clearTimeout(thinkingFallback);
        // Safety cap so Mochi never stays stuck thinking if SLATE closes mid-refine.
        thinkingFallback = window.setTimeout(() => finishRefining(), 180_000);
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
    if (sending) return;
    if (pickerOpen) closePicker();
    else openPicker();
  });

  previewClear.addEventListener("click", () => {
    setImage(null, null);
    input.focus();
  });

  sendBtn.addEventListener("click", () => void submit());

  input.addEventListener("paste", (e: Event) => {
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
    } else if (ke.key === "Escape") {
      if (pickerOpen) {
        ke.preventDefault();
        closePicker();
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
      updateTargetButton();
      input.disabled = sending;
    },
    focus() {
      actions.holdOpen(true);
      void refreshHealthAndTargets();
      void autoFillClipboard();
      input.focus();
    },
  };
}
