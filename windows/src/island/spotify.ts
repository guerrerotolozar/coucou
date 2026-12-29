// Spotify's reports → the page (src-tauri/src/spotify.rs). The parts of
// SpotifyController.swift that touch the app: the pill wears the track's
// title, music starting shows the compact island without a sound, and the
// card reads the player again whenever it comes on screen (seeks made in
// Spotify's own window are never signalled).

import { Bridge, onEvent } from "../core/bridge";
import { pillDefinition } from "../core/pills";
import {
  SPOTIFY_ID, YTMUSIC_ID, mediaStore, isAd, type MediaPlayerId, type SpotifyState,
} from "../core/spotify";
import { State } from "../core/state";
import { emoteMiniBot } from "../mochi/minibots";
import { t } from "../i18n/i18n";

export interface SpotifyHost {
  /** Compact island from hidden, no peek sound. */
  revealSilently(): void;
}

const pillFor = (player: MediaPlayerId) => (player === "ytmusic" ? YTMUSIC_ID : SPOTIFY_ID);
const fallbackName = (player: MediaPlayerId) => (player === "ytmusic" ? "YouTube Music" : "Spotify");

export function registerSpotifyHandlers(island: SpotifyHost) {
  void onEvent<SpotifyState>("spotify", (s) => applySpotify(island, s, "spotify"));
  void onEvent<{ artUrl: string; dataUrl: string }>("spotify-artwork", (art) => {
    mediaStore("spotify").artwork = art;
    State.notify();
  });
  void onEvent<SpotifyState>("ytmusic", (s) => applySpotify(island, s, "ytmusic"));
  void onEvent<{ artUrl: string; dataUrl: string }>("ytmusic-artwork", (art) => {
    mediaStore("ytmusic").artwork = art;
    State.notify();
  });
  State.subscribe(() => {
    syncPillName("spotify");
    syncPillName("ytmusic");
    refreshWhenShown("spotify");
    refreshWhenShown("ytmusic");
  });
}

/** A report from Rust (or the answer to a refresh). */
export function applySpotify(island: SpotifyHost, next: SpotifyState, player: MediaPlayerId = "spotify") {
  const prevTrackId = mediaStore(player).state.track?.id ?? null;
  const wasPlaying = player === "ytmusic" ? State.ytmusicPlaying : State.spotifyPlaying;
  mediaStore(player).state = next;
  syncPillName(player);
  const nowPlaying = player === "ytmusic" ? State.ytmusicPlaying : State.spotifyPlaying;
  const nextTrackId = next.track?.id ?? null;
  if (nowPlaying && nextTrackId && nextTrackId !== prevTrackId) {
    emoteMiniBot(pillFor(player), "happy");
  }
  // Only on not playing → playing (SpotifyController.setPlaying).
  if (!wasPlaying && nowPlaying && !State.paused && State.mode === "hidden") {
    island.revealSilently();
  }
  State.notify();
}

/** SpotifyController.syncTaskName: the track's title, else the pill's name. */
export function syncPillName(player: MediaPlayerId = "spotify") {
  const pillId = pillFor(player);
  const task = State.tasks.find((x) => x.id === pillId);
  if (!task) return;
  const track = mediaStore(player).state.track;
  const title = isAd(track) ? t("Advertisement") : (track?.title ?? "");
  const name = title || (pillDefinition(pillId)?.name ?? fallbackName(player));
  if (task.name !== name) task.name = name;
}

const shown: Record<MediaPlayerId, boolean> = { spotify: false, ytmusic: false };

function refreshWhenShown(player: MediaPlayerId) {
  const pillId = pillFor(player);
  const now = State.mode === "expanded" && State.view === "overview" && State.focusTask?.id === pillId;
  if (now && !shown[player]) void Bridge.spotifyRefresh(player);
  shown[player] = now;
}
