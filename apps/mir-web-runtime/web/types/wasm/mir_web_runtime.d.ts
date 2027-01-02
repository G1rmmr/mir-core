/* tslint:disable */
/* eslint-disable */

export class PlaySession {
    free(): void;
    [Symbol.dispose](): void;
    advance(dt: number, input: string): void;
    /**
     * Step without serializing input, resolving action names or allocating a key list per tick.
     */
    advance_frame(dt: number): void;
    arrows(directions: number): void;
    clear_input(): void;
    /**
     * Re-arm pads on both sides of a host-side pause.
     */
    clear_pad_input(): void;
    clear_pointer(): void;
    click(id: string): void;
    commit_text(text: string): void;
    diagnostics(): string;
    disconnect_pad(slot: number): void;
    frame_json(): string;
    key(code: string, down: boolean): void;
    listener_echo(): number;
    mouse_buttons(buttons: number): void;
    move_debug_window(id: string, dx: number, dy: number): void;
    constructor(project: string);
    pad(slot: number, buttons: number, lx: number, ly: number, rx: number, ry: number): void;
    /**
     * Render-only sidecar of the last frame_json() call. None means there are no particles.
     * Read immediately after frame_json() so both payloads describe the same tick.
     */
    particle_draws_json(): string | undefined;
    play_camera(): string | undefined;
    pointer(x: number, y: number, width: number, height: number): void;
    presentation_options(): string;
    record_presentation(ms: number, frames: number, aspect: number): void;
    sound_cues(): string;
    step(dt: number, input: string): string;
    /**
     * Consume one tick's controller requests, tagged with its scene generation.
     */
    take_rumble_requests(): string | undefined;
    toggle_debug(): void;
    toggle_settings(): void;
    /**
     * A web PointerEvent ID is a 32-bit integer, so no BigInt bridge is needed.
     */
    touch(id: number, phase: number, x: number, y: number, width: number, height: number): void;
    wheel(x: number, y: number): void;
}

export class Viewport {
    private constructor();
    free(): void;
    [Symbol.dispose](): void;
    adapter_name(): string;
    is_debug_header(id: string): boolean;
    pick(scene: string, view: string, x: number, y: number, width: number, height: number): string | undefined;
    render(scene: string, view: string, selected?: string | null): void;
    /**
     * Renders one presented scene with its independently transferred transient particles.
     * The input scene uses the same JSON format as render(); no particle rows are persisted.
     */
    render_with_particles(scene: string, view: string, particles: string, selected?: string | null): void;
    resize(width: number, height: number): void;
    retain_textures(ids: string): void;
    /**
     * Loads a package's atlas pages; `textures` is the project's texture metadata.
     * Call after `retain_textures`, which keeps only the ids it is given.
     */
    set_atlas(atlas: string, textures: string): void;
    /**
     * Select experimental GPU lighting; returns false when the adapter cannot support it.
     */
    set_distance_shadow_mode(mode: string): boolean;
    /**
     * Set the project's light budget before rendering its scenes.
     */
    set_light_limit(limit: number): void;
    /**
     * Select CPU transport or the experimental GPU radiance quality; false means CPU fallback.
     */
    set_radiance_cascade_quality(quality: string): boolean;
    set_texture(id: string, bytes: Uint8Array): void;
    /**
     * Reload the font database from the ordered project paths and encoded package assets.
     */
    set_ui_fonts(paths: string, assets: string): void;
    /**
     * Install optional build-time MSDF pages after loading the packaged fonts.
     */
    set_ui_msdf(pages: string): void;
}

/**
 * Capability for sending user events from scene rules and logic graphs.
 */
export function authored_events_profile(): string;

/**
 * Capability for camera effects and their script command.
 */
export function camera_effects_profile(): string;

/**
 * Capability for camera composition, viewport framing and layer masks.
 */
export function camera_framing_profile(): string;

export function create_viewport(canvas: HTMLCanvasElement): Promise<Viewport>;

/**
 * Capability for fieldless events on sprite exposure entry.
 */
export function exposure_events_profile(): string;

/**
 * Advertises extended sprite maps and the configurable light budget.
 */
export function extended_materials_profile(): string;

/**
 * Capability for tile definitions and independent per-frame clips.
 */
export function independent_tile_clips_profile(): string;

/**
 * Capability for extended key bindings and additional input sources.
 */
export function input_sources_profile(): string;

/**
 * Capability marker for assigned player pad slots.
 */
export function local_pad_slots_profile(): string;

/**
 * Capability for gamepad and mouse bindings and custom deadzones.
 */
export function pad_mouse_input_profile(): string;

/**
 * Capability for transferring the render-only particle sidecar between browser threads.
 */
export function particle_pools_profile(): string;

/**
 * Advertises height maps, normal strength and emitter height.
 */
export function pbr_relief_profile(): string;

/**
 * Capability for pathless kinematic placement in compiled game scripts.
 */
export function physics_teleport_profile(): string;

/**
 * Capability advertised to the exporter for line, polyline, polygon and circle visuals.
 */
export function planar_shapes_profile(): string;

/**
 * The browser player can validate a serialized deployment pool plan.
 */
export function pool_plan_profile(): string;

/**
 * Capability for layered scene content and cross-scene authored targets.
 */
export function scene_world_targets_profile(): string;

/**
 * Version of the input imports available to compiled game scripts.
 */
export function script_input_profile(): string;

/**
 * Capability for script-requested local controller output.
 */
export function script_rumble_profile(): string;

/**
 * Capability advertised to the exporter for sprite mirroring, pivots and drawing styles.
 */
export function sprite_styles_profile(): string;

/**
 * Capability checked before exporting games that access other entities' structured fields.
 */
export function structured_component_fields_profile(): string;

/**
 * Capability advertised to the exporter for package atlas pages.
 */
export function texture_atlas_profile(): string;

/**
 * Capability advertised to the exporter for sprite and tile texture regions.
 */
export function texture_regions_profile(): string;

/**
 * Capability for touch-zone bindings.
 */
export function touch_input_profile(): string;

/**
 * Capability advertised to the exporter for packages with UI fonts.
 */
export function ui_fonts_profile(): string;

/**
 * Capability advertised for linear distance atlas pages and label outlines.
 */
export function ui_msdf_profile(): string;

/**
 * Capability for scripts looking up user events by a former name.
 */
export function user_event_aliases_profile(): string;

/**
 * Capability for list payloads in user events.
 */
export function user_event_lists_profile(): string;

/**
 * Capability for bounded Bézier fills and strokes.
 */
export function vector_paths_profile(): string;

/**
 * Capability advertised to the exporter for live camera viewport textures.
 */
export function viewport_texture_profile(): string;

export type InitInput = RequestInfo | URL | Response | BufferSource | WebAssembly.Module;

export interface InitOutput {
}

export type SyncInitInput = BufferSource | WebAssembly.Module;

/**
 * Instantiates the given `module`, which can either be bytes or
 * a precompiled `WebAssembly.Module`.
 *
 * @param {{ module: SyncInitInput }} module - Passing `SyncInitInput` directly is deprecated.
 *
 * @returns {InitOutput}
 */
export function initSync(module: { module: SyncInitInput } | SyncInitInput): InitOutput;

/**
 * If `module_or_path` is {RequestInfo} or {URL}, makes a request and
 * for everything else, calls `WebAssembly.instantiate` directly.
 *
 * @param {{ module_or_path: InitInput | Promise<InitInput> }} module_or_path - Passing `InitInput` directly is deprecated.
 *
 * @returns {Promise<InitOutput>}
 */
export default function __wbg_init (module_or_path?: { module_or_path: InitInput | Promise<InitInput> } | InitInput | Promise<InitInput>): Promise<InitOutput>;
