// Dual system load view (local laptop | Torre Arturo) — strictly on-demand
// polling every 2 s while visible, 0% CPU and 0 network calls when hidden or
// on any other tab.

import { h, svg } from "./dom";
import { ICONS } from "./icons";
import { Bridge, type VitalsSnapshot } from "../core/bridge";
import { State } from "../core/state";
import type { ViewHost } from "./views";

const POLL_MS = 2000;

interface MeterRow {
  el: HTMLElement;
  val: HTMLElement;
  fill: HTMLElement;
  set(pct: number, text: string, muted?: boolean): void;
}

function levelColor(pct: number): string {
  if (pct >= 85) return "#F4505E";
  if (pct >= 65) return "#F59E0B";
  return "#22C55E";
}

function meterRow(label: string): MeterRow {
  const val = h("span", { class: "vitals-val", text: "—" });
  const fill = h("i", { class: "vitals-fill" });
  const track = h("span", { class: "vitals-track" }, fill);
  const el = h(
    "div",
    { class: "vitals-row" },
    h("span", { class: "vitals-lbl", text: label }),
    track,
    val,
  );
  return {
    el,
    val,
    fill,
    set(pct: number, text: string, muted = false) {
      const clamped = Math.max(0, Math.min(100, Number.isFinite(pct) ? pct : 0));
      fill.style.width = `${clamped.toFixed(1)}%`;
      fill.style.background = muted ? "rgba(255,255,255,0.18)" : levelColor(clamped);
      val.textContent = text;
      val.classList.toggle("muted", muted);
    },
  };
}

function fmtGb(v: number): string {
  return v.toFixed(1);
}

export function buildVitals(): ViewHost {
  // ── Left card: Local PC (visual icon only, no verbose title) ───────────────
  const localDot = h("i", { class: "vitals-dot on" });
  const localHead = h(
    "div",
    { class: "vitals-head" },
    h("span", { class: "vitals-icon" }, svg(ICONS.laptop, 15, { stroke: 1.7 })),
    localDot,
  );
  const localCpu = meterRow("CPU");
  const localRam = meterRow("RAM");
  const localCard = h(
    "div",
    { class: "card vitals-card vitals-local" },
    localHead,
    h("div", { class: "vitals-rows vitals-rows-lg" }, localCpu.el, localRam.el),
  );

  // ── Right card: Torre Arturo (visual icon + online dot + temp + model) ────
  const remoteDot = h("i", { class: "vitals-dot" });
  const remoteTemp = h("span", { class: "vitals-chip" });
  const remoteModel = h("span", { class: "vitals-chip vitals-model" });
  const remoteHead = h(
    "div",
    { class: "vitals-head" },
    h("span", { class: "vitals-icon" }, svg(ICONS.server, 15, { stroke: 1.7 })),
    remoteDot,
    remoteModel,
    remoteTemp,
  );
  const remoteCpu = meterRow("CPU");
  const remoteRam = meterRow("RAM");
  const remoteGpu = meterRow("GPU");
  const remoteVram = meterRow("VRAM");
  const remoteCard = h(
    "div",
    { class: "card vitals-card vitals-remote" },
    remoteHead,
    h("div", { class: "vitals-rows" }, remoteCpu.el, remoteRam.el, remoteGpu.el, remoteVram.el),
  );

  const grid = h("div", { class: "vitals-grid" }, localCard, remoteCard);
  const el = h("div", { class: "view" }, grid);

  let timer: number | null = null;
  let inFlight = false;

  function apply(snap: VitalsSnapshot) {
    const l = snap.local;
    localCpu.set(l.cpu_pct, `${Math.round(l.cpu_pct)}%`);
    localRam.set(l.ram_pct, `${fmtGb(l.ram_used_gb)}/${Math.round(l.ram_total_gb)}G`);

    const r = snap.remote;
    remoteDot.classList.toggle("on", r.online);
    remoteDot.classList.toggle("off", !r.online);
    if (!r.online) {
      remoteTemp.textContent = "";
      remoteTemp.classList.remove("on");
      remoteModel.textContent = "";
      remoteModel.title = "";
      remoteModel.classList.remove("on");
      remoteCpu.set(0, "—", true);
      remoteRam.set(0, "—", true);
      remoteGpu.set(0, "—", true);
      remoteVram.set(0, "—", true);
      return;
    }

    const rRamPct = r.ram_total_gb > 0 ? (r.ram_used_gb / r.ram_total_gb) * 100 : 0;
    const rVramPct = r.vram_total_gb > 0 ? (r.vram_used_gb / r.vram_total_gb) * 100 : 0;
    remoteCpu.set(r.cpu_pct, `${Math.round(r.cpu_pct)}%`);
    remoteRam.set(rRamPct, `${fmtGb(r.ram_used_gb)}/${Math.round(r.ram_total_gb)}G`);
    remoteGpu.set(r.gpu_pct, `${Math.round(r.gpu_pct)}%`);
    remoteVram.set(rVramPct, `${fmtGb(r.vram_used_gb)}/${Math.round(r.vram_total_gb)}G`);

    if (r.gpu_temp_c != null && Number.isFinite(r.gpu_temp_c)) {
      remoteTemp.textContent = `${Math.round(r.gpu_temp_c)}°C`;
      remoteTemp.classList.add("on");
    } else {
      remoteTemp.textContent = "";
      remoteTemp.classList.remove("on");
    }

    if (r.ollama_model) {
      remoteModel.textContent = r.ollama_model;
      remoteModel.title = r.ollama_model;
      remoteModel.classList.add("on");
    } else {
      remoteModel.textContent = "";
      remoteModel.title = "";
      remoteModel.classList.remove("on");
    }
  }

  async function pollOnce() {
    if (inFlight) return;
    inFlight = true;
    try {
      const snap = await Bridge.vitalsSnapshot();
      if (snap) apply(snap);
    } catch {
      // Ignore transient IPC errors.
    } finally {
      inFlight = false;
    }
  }

  function updatePolling() {
    const visible = State.mode === "expanded" && State.view === "vitals";
    if (visible && timer == null) {
      void pollOnce();
      timer = window.setInterval(() => void pollOnce(), POLL_MS);
    } else if (!visible && timer != null) {
      window.clearInterval(timer);
      timer = null;
    }
  }

  State.subscribe(() => updatePolling());

  return {
    el,
    sync() {
      updatePolling();
    },
  };
}
