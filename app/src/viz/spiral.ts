/**
 * The Spiral: every active session a seed on a golden-angle spiral, and every event a mote that
 * leaves its session's seed when it happens and spirals into the core, where rows land in the
 * table.
 *
 * Positions, paths and fades are computed on the GPU from a time uniform, so a frame costs the
 * CPU the same however many seeds and motes there are: it sets the time and uploads the motes
 * and seeds that changed since the previous frame.
 */

import * as THREE from "three";

/** The golden angle, in radians: seeds this far apart around the disc never line up. */
const GOLDEN_ANGLE = Math.PI * (3 - Math.sqrt(5));
/** The share of the disc's area left empty around the core. */
const HOLE = 0.08;
/** Turns, in radians, a mote makes on its way to the core. */
const TWIST = 2.2;
/** How long, in seconds, a mote takes to reach the core: each takes a share between these. */
const MOTE_LIFE: [number, number] = [1.4, 2.4];
/** Points per mote: its head, then a trail along the way it came. */
const TRAIL = 4;
/** Seconds between a mote's trail points. */
const TRAIL_STEP = 0.03;
/** The most motes the GPU keeps; the ring grows to this as the event rate needs. */
const MAX_MOTES = 1 << 20;
/** Colors: one per kind of event, then the color of a seed with no state yet. */
export const COLORS = 8;

/** Where `slot` sits on a disc of `capacity` slots: shared by both shaders and picking. */
const POSITION_GLSL = /* glsl */ `
  uniform float uCapacity;
  vec2 seedPosition(float slot) {
    float r = sqrt((slot + ${HOLE.toFixed(3)} * uCapacity) / (uCapacity * ${(1 + HOLE).toFixed(3)}));
    float a = slot * ${GOLDEN_ANGLE.toFixed(8)};
    return r * vec2(cos(a), sin(a));
  }
`;

const SEED_VERTEX = /* glsl */ `
  ${POSITION_GLSL}
  uniform float uTime;
  uniform float uSeedPx;
  uniform float uMotion;
  uniform vec3 uColors[${COLORS}];
  attribute float aState;
  attribute float aLast;
  attribute float aBorn;
  attribute float aEnded;
  varying vec3 vColor;
  varying float vAlpha;
  void main() {
    float slot = float(gl_VertexID);
    float since = uTime - aLast;
    // A seed swells as its latest event leaves it; one still to come does not count yet.
    float pulse = since >= 0.0 ? uMotion * max(0.0, 1.0 - since / 1.2) : 0.0;
    float shown = clamp((uTime - aBorn) / 0.6, 0.0, 1.0) * (1.0 - clamp((uTime - aEnded) / 3.0, 0.0, 1.0));
    float quiet = since > 120.0 ? 0.3 : 0.62;
    vAlpha = aBorn > uTime ? 0.0 : shown * mix(quiet, 1.0, pulse);
    vColor = uColors[int(aState)];
    gl_Position = projectionMatrix * modelViewMatrix * vec4(seedPosition(slot), 0.0, 1.0);
    gl_PointSize = vAlpha > 0.0 ? uSeedPx * (1.0 + 0.9 * pulse) : 0.0;
  }
`;

const SEED_FRAGMENT = /* glsl */ `
  varying vec3 vColor;
  varying float vAlpha;
  void main() {
    float d = length(gl_PointCoord - 0.5);
    float edge = 1.0 - smoothstep(0.38, 0.5, d);
    if (edge * vAlpha < 0.01) discard;
    gl_FragColor = vec4(vColor, edge * vAlpha);
  }
`;

const MOTE_VERTEX = /* glsl */ `
  ${POSITION_GLSL}
  uniform float uTime;
  uniform float uMotePx;
  uniform float uCore;
  uniform vec3 uColors[${COLORS}];
  attribute float aSlot;
  attribute float aBirth;
  attribute float aKind;
  attribute float aJitter;
  varying vec3 vColor;
  varying float vAlpha;
  varying float vHead;
  void main() {
    // Each mote is ${TRAIL} points: its head, then each trail point a little behind it in time.
    float trail = float(gl_VertexID % ${TRAIL});
    float life = mix(${MOTE_LIFE[0].toFixed(2)}, ${MOTE_LIFE[1].toFixed(2)}, aJitter);
    float t = (uTime - aBirth - trail * ${TRAIL_STEP.toFixed(3)}) / life;
    if (t < 0.0 || t > 1.0) {
      gl_Position = vec4(2.0, 2.0, 2.0, 1.0);
      gl_PointSize = 0.0;
      vAlpha = 0.0;
      return;
    }
    vec2 origin = seedPosition(aSlot);
    float r0 = length(origin);
    float a0 = atan(origin.y, origin.x);
    // Slow as it leaves its seed, fast as the core takes it in.
    float e = t * t;
    float r = mix(r0, uCore * 0.35, e);
    float a = a0 + ${TWIST.toFixed(2)} * e;
    vColor = uColors[int(aKind)];
    vHead = trail == 0.0 ? 1.0 : 0.0;
    float fade = 1.0 - trail / ${TRAIL}.0;
    vAlpha = fade * smoothstep(0.0, 0.06, t) * (1.0 - smoothstep(0.82, 1.0, t));
    gl_Position = projectionMatrix * modelViewMatrix * vec4(r * cos(a), r * sin(a), 0.0, 1.0);
    gl_PointSize = uMotePx * mix(1.0, 0.55, e) * mix(1.0, 0.45, trail / ${TRAIL}.0);
  }
`;

const MOTE_FRAGMENT = /* glsl */ `
  uniform float uHot;
  varying vec3 vColor;
  varying float vAlpha;
  varying float vHead;
  void main() {
    float d = length(gl_PointCoord - 0.5);
    float glow = 1.0 - smoothstep(0.05, 0.5, d);
    if (glow * vAlpha < 0.01) discard;
    // On a dark page a head burns white at its center; on a light one it keeps its color.
    float center = uHot * vHead * (1.0 - smoothstep(0.0, 0.22, d));
    vec3 color = mix(vColor, vec3(1.0), center * 0.55);
    gl_FragColor = vec4(color, glow * vAlpha);
  }
`;

const CORE_VERTEX = /* glsl */ `
  varying vec2 vUv;
  void main() {
    vUv = position.xy;
    gl_Position = projectionMatrix * modelViewMatrix * vec4(position, 1.0);
  }
`;

const CORE_FRAGMENT = /* glsl */ `
  uniform float uCore;
  uniform float uLevel;
  uniform float uHot;
  uniform vec3 uInk;
  varying vec2 vUv;
  void main() {
    // A glow with no rim, so motes fade into it rather than strike a disc.
    float d = length(vUv) / uCore;
    float glow = pow(max(0.0, 1.0 - d), 2.5);
    float alpha = glow * (0.35 + 0.55 * uLevel);
    if (alpha < 0.01) discard;
    // On a dark page its center runs hot as events land, like the motes' heads.
    vec3 color = mix(uInk, vec3(1.0), uHot * glow * glow * (0.2 + 0.5 * uLevel));
    gl_FragColor = vec4(color, alpha);
  }
`;

/** What a seed shows, in seconds on the view's clock. */
export interface SeedState {
  /** The color index of what the session is doing. */
  color: number;
  /** When its latest event came. */
  last: number;
  /** When it first appeared, so it fades in. */
  born: number;
  /** When it ended, so it fades out; Infinity while it works. */
  ended: number;
}

export interface SpiralColors {
  /** One linear-RGB triple per color index. */
  colors: THREE.Color[];
  ink: THREE.Color;
  /** Whether the page is dark, where motes add light rather than paint over the page. */
  dark: boolean;
}

/** The three.js scene of the Spiral, drawn into `canvas`. */
export class SpiralView {
  private readonly renderer: THREE.WebGLRenderer;
  private readonly scene = new THREE.Scene();
  private readonly camera = new THREE.OrthographicCamera(-1, 1, 1, -1, -1, 1);
  private readonly uniforms = {
    uTime: { value: 0 },
    uCapacity: { value: 256 },
    uSeedPx: { value: 4 },
    uMotePx: { value: 3 },
    uCore: { value: Math.sqrt(HOLE / (1 + HOLE)) },
    uLevel: { value: 0 },
    uMotion: { value: 1 },
    uColors: { value: Array.from({ length: COLORS }, () => new THREE.Color(0x888888)) },
    uInk: { value: new THREE.Color(0x222222) },
    uHot: { value: 1 },
  };
  private seeds!: THREE.Points;
  /** The seeds' attribute arrays, written in place. */
  private seedArrays!: Record<"aState" | "aLast" | "aBorn" | "aEnded", Float32Array>;
  private seedSlots = 0;
  private seedDirty: [number, number] | undefined;
  private motes!: THREE.Points;
  private moteArrays!: Record<"aSlot" | "aBirth" | "aKind" | "aJitter", Float32Array>;
  private moteSlots = 0;
  private moteHead = 0;
  private moteDirty: [number, number] | undefined;
  private readonly seedMaterial: THREE.ShaderMaterial;
  private readonly moteMaterial: THREE.ShaderMaterial;
  private width = 1;
  private height = 1;
  private targetCapacity = 256;

  constructor(canvas: HTMLCanvasElement) {
    this.renderer = new THREE.WebGLRenderer({ canvas, antialias: false, alpha: true, powerPreference: "high-performance" });
    this.renderer.setClearColor(0x000000, 0);
    this.seedMaterial = new THREE.ShaderMaterial({
      uniforms: this.uniforms,
      vertexShader: SEED_VERTEX,
      fragmentShader: SEED_FRAGMENT,
      transparent: true,
      depthTest: false,
    });
    this.moteMaterial = new THREE.ShaderMaterial({
      uniforms: this.uniforms,
      vertexShader: MOTE_VERTEX,
      fragmentShader: MOTE_FRAGMENT,
      transparent: true,
      depthTest: false,
    });
    const core = new THREE.Mesh(
      new THREE.CircleGeometry(this.uniforms.uCore.value * 1.6, 64),
      new THREE.ShaderMaterial({ uniforms: this.uniforms, vertexShader: CORE_VERTEX, fragmentShader: CORE_FRAGMENT, transparent: true, depthTest: false }),
    );
    core.renderOrder = 2;
    this.scene.add(core);
    this.growSeeds(1024);
    this.growMotes(1 << 16);
  }

  /** Sizes the drawing buffer to `width` by `height` CSS pixels. */
  resize(width: number, height: number): void {
    this.width = Math.max(1, width);
    this.height = Math.max(1, height);
    this.renderer.setPixelRatio(Math.min(window.devicePixelRatio || 1, 2));
    this.renderer.setSize(this.width, this.height, false);
    // The disc fills the shorter side, with a margin.
    const aspect = this.width / this.height;
    const half = 1.06;
    this.camera.left = -half * Math.max(1, aspect);
    this.camera.right = half * Math.max(1, aspect);
    this.camera.top = half * Math.max(1, 1 / aspect);
    this.camera.bottom = -half * Math.max(1, 1 / aspect);
    this.camera.updateProjectionMatrix();
    this.sizePoints();
  }

  setColors({ colors, ink, dark }: SpiralColors): void {
    colors.forEach((color, i) => this.uniforms.uColors.value[i].copy(color));
    this.uniforms.uInk.value.copy(ink);
    this.uniforms.uHot.value = dark ? 1 : 0;
    const blending = dark ? THREE.AdditiveBlending : THREE.NormalBlending;
    this.moteMaterial.blending = blending;
    this.moteMaterial.needsUpdate = true;
  }

  /** Whether seeds pulse and motes fly; off for readers who ask for less motion. */
  setMotion(moving: boolean): void {
    this.uniforms.uMotion.value = moving ? 1 : 0;
    this.motes.visible = moving;
  }

  /** How bright the core is, 0 to 1: the share of the busiest second the current one reached. */
  setLevel(level: number): void {
    this.uniforms.uLevel.value = Math.max(0, Math.min(1, level));
  }

  /** Makes room for slots below `slots`; the disc eases to its new size. */
  setCapacity(slots: number): void {
    this.targetCapacity = Math.max(256, slots);
    if (slots > this.seedSlots) this.growSeeds(Math.max(slots, this.seedSlots * 2));
  }

  setSeed(slot: number, state: SeedState): void {
    const arrays = this.seedArrays;
    arrays.aState[slot] = state.color;
    arrays.aLast[slot] = state.last;
    arrays.aBorn[slot] = state.born;
    arrays.aEnded[slot] = Number.isFinite(state.ended) ? state.ended : 1e9;
    this.seedDirty = this.seedDirty ? [Math.min(this.seedDirty[0], slot), Math.max(this.seedDirty[1], slot)] : [slot, slot];
  }

  clearSeed(slot: number): void {
    this.setSeed(slot, { color: COLORS - 1, last: -1e9, born: 1e9, ended: -1e9 });
  }

  /**
   * Makes room for `adding` more motes beside the `flying` ones whose flights have not ended:
   * the ring writes over its oldest motes, so it keeps twice what can still be in the air.
   */
  reserve(flying: number, adding: number): void {
    let slots = this.moteSlots;
    while ((flying + adding) * TRAIL * 2 > slots && slots < MAX_MOTES * TRAIL) slots *= 2;
    if (slots > this.moteSlots) this.growMotes(slots);
  }

  /** Sends a mote of color `color` from `slot` at time `birth`. */
  addMote(slot: number, birth: number, color: number): void {
    const first = this.moteHead;
    this.moteHead = (this.moteHead + TRAIL) % this.moteSlots;
    const { aSlot, aBirth, aKind, aJitter } = this.moteArrays;
    const jitter = Math.random();
    // A mote's points sit together, so a point's index modulo TRAIL is its place in the trail.
    aSlot.fill(slot, first, first + TRAIL);
    aBirth.fill(birth, first, first + TRAIL);
    aKind.fill(color, first, first + TRAIL);
    aJitter.fill(jitter, first, first + TRAIL);
    const last = first + TRAIL - 1;
    this.moteDirty = this.moteDirty ? [Math.min(this.moteDirty[0], first), Math.max(this.moteDirty[1], last)] : [first, last];
  }

  /** Draws the scene at `time`, in seconds on the view's clock. */
  render(time: number): void {
    this.uniforms.uTime.value = time;
    const capacity = this.uniforms.uCapacity.value;
    if (Math.abs(capacity - this.targetCapacity) > 0.5) {
      this.uniforms.uCapacity.value = capacity + (this.targetCapacity - capacity) * 0.08;
      this.sizePoints();
    }
    this.flush(this.seeds, ["aState", "aLast", "aBorn", "aEnded"], this.seedDirty);
    this.seedDirty = undefined;
    this.flush(this.motes, ["aSlot", "aBirth", "aKind", "aJitter"], this.moteDirty);
    this.moteDirty = undefined;
    this.renderer.render(this.scene, this.camera);
  }

  /** The slot nearest `x`, `y` (CSS pixels from the canvas's top left) among `used`, if one is close. */
  pick(x: number, y: number, used: Iterable<number>): number | undefined {
    const world = this.toWorld(x, y);
    const capacity = this.uniforms.uCapacity.value;
    const spacing = Math.sqrt(Math.PI / capacity);
    let best: number | undefined;
    let bestDistance = (spacing * 0.9) ** 2;
    for (const slot of used) {
      const [sx, sy] = seedPosition(slot, capacity);
      const d = (sx - world[0]) ** 2 + (sy - world[1]) ** 2;
      if (d < bestDistance) {
        bestDistance = d;
        best = slot;
      }
    }
    return best;
  }

  /** Where `slot` is drawn, in CSS pixels from the canvas's top left. */
  screenPosition(slot: number): [number, number] {
    const [x, y] = seedPosition(slot, this.uniforms.uCapacity.value);
    const sx = ((x - this.camera.left) / (this.camera.right - this.camera.left)) * this.width;
    const sy = ((this.camera.top - y) / (this.camera.top - this.camera.bottom)) * this.height;
    return [sx, sy];
  }

  dispose(): void {
    this.scene.traverse((object) => {
      if (object instanceof THREE.Points || object instanceof THREE.Mesh) {
        object.geometry.dispose();
        (object.material as THREE.Material).dispose();
      }
    });
    this.renderer.dispose();
  }

  private toWorld(x: number, y: number): [number, number] {
    return [
      this.camera.left + (x / this.width) * (this.camera.right - this.camera.left),
      this.camera.top - (y / this.height) * (this.camera.top - this.camera.bottom),
    ];
  }

  /** Seeds fill most of the space between neighbours; motes are a little smaller. */
  private sizePoints(): void {
    const pixelRatio = this.renderer.getPixelRatio();
    const discPx = (Math.min(this.width, this.height) / 2 / 1.06) * pixelRatio;
    const spacing = discPx * Math.sqrt(Math.PI / this.uniforms.uCapacity.value);
    this.uniforms.uSeedPx.value = Math.max(1.2 * pixelRatio, Math.min(7 * pixelRatio, spacing * 0.5));
    this.uniforms.uMotePx.value = Math.max(3.5 * pixelRatio, Math.min(9 * pixelRatio, spacing * 0.95));
  }

  private growSeeds(slots: number): void {
    const names = ["aState", "aLast", "aBorn", "aEnded"];
    const geometry = new THREE.BufferGeometry();
    geometry.setAttribute("position", new THREE.BufferAttribute(new Float32Array(slots * 3), 3));
    for (const name of names) {
      const array = new Float32Array(slots);
      const old = this.seeds?.geometry.getAttribute(name)?.array as Float32Array | undefined;
      if (old) array.set(old);
      // New slots start empty: not yet born.
      if (name === "aBorn") array.fill(1e9, old?.length ?? 0);
      if (name === "aState") array.fill(COLORS - 1, old?.length ?? 0);
      geometry.setAttribute(name, new THREE.BufferAttribute(array, 1).setUsage(THREE.DynamicDrawUsage));
    }
    this.replace("seeds", new THREE.Points(geometry, this.seedMaterial));
    this.seedArrays = Object.fromEntries(
      names.map((name) => [name, geometry.getAttribute(name).array as Float32Array]),
    ) as SpiralView["seedArrays"];
    this.seeds.frustumCulled = false;
    this.seeds.renderOrder = 0;
    this.seedSlots = slots;
  }

  private growMotes(slots: number): void {
    const names = ["aSlot", "aBirth", "aKind", "aJitter"];
    const geometry = new THREE.BufferGeometry();
    geometry.setAttribute("position", new THREE.BufferAttribute(new Float32Array(slots * 3), 3));
    for (const name of names) {
      const array = new Float32Array(slots);
      const old = this.motes?.geometry.getAttribute(name)?.array as Float32Array | undefined;
      if (old) array.set(old);
      // Unwritten motes are born never.
      if (name === "aBirth") array.fill(-1e9, old?.length ?? 0);
      geometry.setAttribute(name, new THREE.BufferAttribute(array, 1).setUsage(THREE.DynamicDrawUsage));
    }
    // The motes kept now fill the front, so writing continues after them.
    if (this.motes) this.moteHead = this.moteSlots;
    this.replace("motes", new THREE.Points(geometry, this.moteMaterial));
    this.moteArrays = Object.fromEntries(
      names.map((name) => [name, geometry.getAttribute(name).array as Float32Array]),
    ) as SpiralView["moteArrays"];
    this.motes.frustumCulled = false;
    this.motes.renderOrder = 1;
    this.moteSlots = slots;
  }

  private replace(field: "seeds" | "motes", points: THREE.Points): void {
    const old = this[field] as THREE.Points | undefined;
    if (old) {
      this.scene.remove(old);
      old.geometry.dispose();
      points.visible = old.visible;
    }
    this[field] = points;
    this.scene.add(points);
  }

  private flush(points: THREE.Points, names: string[], dirty: [number, number] | undefined): void {
    if (!dirty) return;
    for (const name of names) {
      const attribute = points.geometry.getAttribute(name) as THREE.BufferAttribute;
      attribute.clearUpdateRanges();
      attribute.addUpdateRange(dirty[0], dirty[1] - dirty[0] + 1);
      attribute.needsUpdate = true;
    }
  }
}

/** Where `slot` sits on a disc of `capacity` slots, as the shaders place it. */
export function seedPosition(slot: number, capacity: number): [number, number] {
  const r = Math.sqrt((slot + HOLE * capacity) / (capacity * (1 + HOLE)));
  const a = slot * GOLDEN_ANGLE;
  return [r * Math.cos(a), r * Math.sin(a)];
}
