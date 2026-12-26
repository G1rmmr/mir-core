// Messages between the page (preview.ts) and the simulation worker (runtime-worker.ts),
// and the parts of the game package JSON the page reads. Types only: nothing is emitted.

/** Held state of the legacy input path, for players built before per-device frames. */
export interface Held {
  jump?: boolean;
  dash?: boolean;
  actions?: string[];
}
export interface LegacyInput extends Held {
  move_x: number;
  move_y: number;
}

/** One device sample for `PlaySession`; `kind` names the method it reaches. */
export type DeviceEvent =
  | { kind: "key"; code: string; down: boolean }
  | { kind: "arrows"; directions: number }
  | { kind: "pointer"; x: number; y: number; width: number; height: number }
  | { kind: "leave" }
  | { kind: "mouse"; buttons: number }
  | { kind: "wheel"; x: number; y: number }
  | { kind: "touch"; id: number; phase: number; x: number; y: number; width: number; height: number }
  | { kind: "text"; text: string }
  | { kind: "pad"; slot: number; buttons: number; lx: number; ly: number; rx: number; ry: number }
  | { kind: "disconnect"; slot: number };

export type ToWorker =
  | { type: "start"; project: Project; aspect: number }
  | { type: "click"; id: string }
  | { type: "input"; disconnected: boolean; local?: Held; input: LegacyInput }
  | { type: "clear-input" }
  | ({ type: "device" } & DeviceEvent)
  | { type: "pause"; paused: boolean }
  | { type: "step" }
  | { type: "breakpoint"; target: number | null }
  | { type: "toggle-settings" }
  | { type: "move-window"; id: string; dx: number; dy: number }
  | { type: "toggle-debug" }
  | { type: "presentation"; elapsed: number; frames: number; aspect: number }
  | { type: "profile"; enabled: boolean }
  | { type: "stop" };

/** `PlaySession.presentation_options()`. */
export interface PresentationOptions {
  debug: boolean;
  scene: string;
  generation: number;
  resolution: [number, number] | null;
  /** Gain of each sounding entity, by entity id. */
  gains: Record<string, number>;
}
/** `mir_engine::runtime::Diagnostic`. */
export interface Diagnostic {
  severity?: "notice" | "error";
  entity: string | null;
  file: string;
  message: string;
}
export interface SoundCue {
  sound: string;
  gain: number;
}
export interface SoundCueBatch {
  generation: number;
  sounds: SoundCue[];
}

export interface RumbleRequest {
  strong: number;
  weak: number;
  duration_ms: number;
}
export type RumbleBatch = [generation: number, requests: (RumbleRequest | null)[]];

export type FromWorker =
  | { type: "ready"; frames: boolean }
  | {
      type: "frame";
      /** Scene JSON for `Viewport.render`. */
      scene: string;
      /** Render-only particles for this same frame; absent for empty and legacy frames. */
      particleDraws?: string;
      /** View JSON, or undefined when the scene has no play camera. */
      camera: string | undefined;
      tick: number;
      paused: boolean;
      options: PresentationOptions;
      echo: number;
      diagnostics: Diagnostic[];
      cues: SoundCueBatch[];
      rumble: RumbleBatch[];
    }
  | { type: "breakpoint"; target: number | null }
  | { type: "sample"; samples: number; total: number; peak: number; tick: number; paused: boolean }
  | { type: "debug-state"; paused: boolean; tick: number }
  | { type: "error"; message: string };

// ---- Game package ---------------------------------------------------------------

export interface Clip {
  start?: number;
  end?: number;
  breakpoint?: number | null;
  looping?: boolean;
}
export interface Sound {
  source?: string;
  autoplay?: boolean;
  volume?: number;
  clip?: Clip;
}
export interface Entity {
  id: string;
  name: string;
  transform?: unknown;
  components?: unknown;
  ui?: { kind: string };
  sound?: Sound;
}
export interface Scene {
  id: string;
  entities: Entity[];
}
/** A binding row; `keys` holds two slots, or `sources` a longer list. */
export interface StoredBinding {
  name: string;
  keys?: (string | null)[];
  sources?: (string | null)[];
  /** Thousandths. */
  deadzone?: number;
}
export interface Project {
  scene: Scene;
  flow?: { scenes?: Scene[] };
  textures?: Record<string, unknown>;
  /** Older projects store bindings as pairs of key codes. */
  settings?: { bindings?: StoredBinding[] | (string | null)[][]; ui_fonts?: string[]; light_limit?: number };
}
export interface Atlas {
  pages: unknown[];
  placements: Record<string, unknown>;
}
/** game.json of a web export, or a bare project. */
export interface GameFile {
  project?: Project;
  textures?: Record<string, string>;
  sounds?: Record<string, string>;
  ui_fonts?: Record<string, string>;
  ui_msdf?: unknown[];
  atlas?: Atlas | null;
}
