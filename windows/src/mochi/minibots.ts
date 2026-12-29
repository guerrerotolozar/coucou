// Mini Mochis (pills + compact grid) — port of MiniBotCanvasView.
// Each canvas owns a BotEngine; the island's frame loop ticks every live one.

import { BotEngine, hexToRGB } from "./engine";
import type { BotEmoteName } from "../core/layout";
import type { AgentTask } from "../core/state";
import type { Outfit } from "./wardrobe";

interface MiniBot {
  canvas: HTMLCanvasElement;
  engine: BotEngine;
  cssSize: number;
  taskId: string;
  /** Asked every frame: whether this one dances (the music pill's, MiniBotCanvasView). */
  dancing?: () => boolean;
}

const live = new Map<HTMLCanvasElement, MiniBot>();

/**
 * Creates a mini Mochi whose **body** is `bodySize` CSS pixels across.
 *
 * The engine draws the body at 60 % of its canvas, so the canvas is
 * `bodySize / 0.6` and is centred in a `bodySize` slot, overflowing it — the
 * same thing SwiftUI does with a `.frame(width: 22/0.6)` inside a
 * `.frame(width: 22)`. Sizing the canvas itself to `bodySize` would shrink the
 * whole drawing to 60 %, which is what used to happen.
 */
export function createMiniBot(
  task: AgentTask,
  bodySize: number,
  dancing?: () => boolean,
  outfit: Outfit = "none",
  fullStyle = false,
): HTMLElement {
  const slot = document.createElement("span");
  slot.className = "mini";
  slot.style.width = `${bodySize}px`;
  slot.style.height = `${bodySize}px`;

  const canvas = document.createElement("canvas");
  const engineSize = bodySize / 0.6;
  const dpr = Math.min(2, window.devicePixelRatio || 1);
  canvas.width = Math.round(engineSize * dpr);
  canvas.height = Math.round(engineSize * dpr);
  canvas.style.width = `${engineSize}px`;
  canvas.style.height = `${engineSize}px`;
  slot.append(canvas);

  const engine = new BotEngine();
  engine.isMini = !fullStyle;
  engine.bodyColor = hexToRGB(task.color);
  engine.setState(task.state, true);
  // Subtle natural phase offset so secondary Mochis don't blink/breathe in lockstep with the main one.
  let hash = 0;
  for (let i = 0; i < task.id.length; i++) hash = (hash * 31 + task.id.charCodeAt(i)) | 0;
  engine.update(0.7 + ((Math.abs(hash) % 13) * 0.1));
  if (outfit !== "none") engine.setOutfit(outfit, false);
  if (task.emote) engine.setPermanentEmote(task.emote);
  if (task.miniEye) {
    engine.permanentEye = task.miniEye;
    engine.eyeOverride = task.miniEye;
    engine.eyeOverrideUntil = Number.POSITIVE_INFINITY;
  }

  live.set(canvas, { canvas, engine, cssSize: engineSize, taskId: task.id, dancing });
  return slot;
}

export function releaseMiniBot(canvas: HTMLCanvasElement) {
  live.delete(canvas);
}

/** Drops every canvas no longer in the document (views are rebuilt wholesale). */
export function pruneMiniBots() {
  for (const [canvas] of live) {
    if (!canvas.isConnected) live.delete(canvas);
  }
}

export function syncMiniBotStates(tasks: AgentTask[], outfitFor?: (taskId: string) => Outfit) {
  for (const mb of live.values()) {
    const task = tasks.find((t) => t.id === mb.taskId);
    if (!task) continue;
    mb.engine.setState(task.state);
    mb.engine.bodyColor = hexToRGB(task.color);
    if (outfitFor) mb.engine.setOutfit(outfitFor(mb.taskId), false);
  }
}

export function emoteMiniBot(taskId: string, emote: BotEmoteName) {
  for (const mb of live.values()) {
    if (mb.taskId === taskId) mb.engine.triggerEmote(emote);
  }
}

export function miniBotsBusy(): boolean {
  for (const mb of live.values()) {
    if ((mb.dancing?.() ?? false) || mb.engine.busy) return true;
  }
  return false;
}

export function tickMiniBots(dt: number, look?: { x: number; y: number } | null) {
  const dpr = Math.min(2, window.devicePixelRatio || 1);
  for (const mb of live.values()) {
    const ctx = mb.canvas.getContext("2d");
    if (!ctx) continue;
    if (look) {
      mb.engine.lookX = look.x;
      mb.engine.lookY = look.y;
    }
    mb.engine.setDancing(mb.dancing?.() ?? false);
    mb.engine.update(dt);
    // Sized at creation: the island may have moved to a monitor of another scale.
    const px = Math.round(mb.cssSize * dpr);
    if (mb.canvas.width !== px) {
      mb.canvas.width = px;
      mb.canvas.height = px;
    }
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    ctx.clearRect(0, 0, mb.cssSize, mb.cssSize);
    ctx.save();
    mb.engine.applyDance(ctx, mb.cssSize, mb.cssSize);
    mb.engine.draw(ctx, mb.cssSize, mb.cssSize);
    ctx.restore();
  }
}

export const miniBotCount = () => live.size;
