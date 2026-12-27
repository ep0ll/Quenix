/// Strict TypeScript definitions for Tyvix (executed via the Velto CLI).
/// Zero implicit `any`: every Nix value, lazy proxy, flake reference, and
/// derivation helper is strictly typed.

declare type NixPrimitive = null | boolean | number | string;

declare type NixSystem =
  | "aarch64-darwin"
  | "x86_64-darwin"
  | "aarch64-linux"
  | "x86_64-linux"
  | (string & {});

declare type FlakeRef =
  | "nixpkgs"
  | `nixpkgs/${string}`
  | `github:${string}`
  | `gitlab:${string}`
  | `sourcehut:${string}`
  | `git+https://${string}`
  | `git+http://${string}`
  | `git+ssh://${string}`
  | `git+file://${string}`
  | `hg+https://${string}`
  | `tarball+https://${string}`
  | `https://${string}`
  | `path:${string}`
  | `./${string}`
  | `../${string}`
  | `/${string}`
  | (string & {});

declare type NixValue =
  | NixPrimitive
  | NixList<NixValue>
  | NixAttrSet<NixValue>
  | NixFunction<never, NixValue>;

declare interface NixList<T = NixValue> extends ReadonlyArray<T> {}

declare interface NixAttrSet<T = NixValue> extends ReadonlyMap<string, T> {}

declare interface NixFunction<A = NixValue, R = NixValue> {
  (arg: A, ...rest: ReadonlyArray<NixValue>): R;
}

declare type JsonValue =
  | null
  | boolean
  | number
  | string
  | ReadonlyArray<JsonValue>
  | { readonly [key: string]: JsonValue };

declare type NixToJson<T> =
  T extends NixPrimitive ? T
  : T extends LazyNix<infer U> ? NixToJson<U>
  : T extends ReadonlyMap<string, infer V> ? { readonly [key: string]: NixToJson<V> }
  : T extends ReadonlyArray<infer U> ? ReadonlyArray<NixToJson<U>>
  : T extends object ? { readonly [K in keyof T]: NixToJson<T[K]> }
  : JsonValue;

declare interface NixSource {
  readonly outPath: string;
  readonly rev?: string;
  readonly shortRev?: string;
  readonly lastModified?: number;
  readonly lastModifiedDate?: string;
  readonly narHash?: string;
}

declare interface NixLicense {
  readonly fullName: string;
  readonly shortName: string;
  readonly spdxId?: string;
  readonly url?: string;
  readonly free: boolean;
  readonly redistributable: boolean;
  readonly deprecated: boolean;
}

declare interface NixMaintainerKey {
  readonly fingerprint: string;
}

declare interface NixMaintainer {
  readonly name: string;
  readonly email?: string;
  readonly github?: string;
  readonly githubId?: number;
  readonly matrix?: string;
  readonly keys?: ReadonlyArray<NixMaintainerKey>;
}

declare interface NixMeta {
  readonly name?: string;
  readonly description?: string;
  readonly longDescription?: string;
  readonly homepage?: string | ReadonlyArray<string>;
  readonly changelog?: string;
  readonly license?: NixLicense | ReadonlyArray<NixLicense>;
  readonly maintainers?: ReadonlyArray<NixMaintainer>;
  readonly platforms?: ReadonlyArray<NixSystem>;
  readonly mainProgram?: string;
  readonly position?: string;
  readonly outputsToInstall?: ReadonlyArray<string>;
  readonly available?: boolean;
  readonly broken?: boolean;
  readonly unfree?: boolean;
  readonly insecure?: boolean;
  readonly unsupported?: boolean;
}

declare interface NixDerivationArgs {
  readonly pname?: string;
  readonly version?: string;
  readonly name?: string;
  readonly src?: string | LazyNix<NixSource> | LazyNix<unknown>;
  readonly buildInputs?: ReadonlyArray<LazyNix<NixDerivation> | string>;
  readonly nativeBuildInputs?: ReadonlyArray<LazyNix<NixDerivation> | string>;
  readonly propagatedBuildInputs?: ReadonlyArray<LazyNix<NixDerivation> | string>;
  readonly configureFlags?: ReadonlyArray<string>;
  readonly makeFlags?: ReadonlyArray<string>;
  readonly buildPhase?: string;
  readonly installPhase?: string;
  readonly meta?: NixMeta;
  readonly [key: string]: unknown;
}

declare interface NixDerivation {
  readonly name: string;
  readonly pname?: string;
  readonly version?: string;
  readonly system: NixSystem;
  readonly outPath: string;
  readonly drvPath: string;
  readonly meta: NixMeta;
  readonly passthru?: { readonly [key: string]: unknown };
  readonly override: (args: Record<string, unknown>) => LazyNix<NixDerivation>;
  readonly overrideAttrs: (
    args: Partial<NixDerivationArgs> | Record<string, unknown>
  ) => LazyNix<NixDerivation>;
}

declare interface LazyNixBase<T> {
  /** Return the underlying Nix expression string without forcing evaluation. */
  toExpr(): string;
  /** Force evaluation of this expression via `quenixd`. */
  value(): T;
  /** Alias for `value()`. */
  force(): T;
  /** Evaluate in a single `builtins.toJSON` pass (falls back to `mapToObject` if needed). */
  toJSON(): NixToJson<T>;
  /** Return `builtins.attrNames` for this expression. */
  keys(): ReadonlyArray<string>;
  /** Return `builtins.typeOf` for this expression. */
  typeOf():
    | "int"
    | "float"
    | "bool"
    | "string"
    | "path"
    | "null"
    | "set"
    | "list"
    | "lambda";
  /** Check whether attribute `key` exists (`expr ? "key"`). */
  has(key: string): boolean;
  /** Lazily call `.override (args)` on the underlying Nix expression. */
  override(args: Record<string, unknown>): LazyNix<T>;
  /** Lazily call `.overrideAttrs (args)` on the underlying Nix expression. */
  overrideAttrs(args: Record<string, unknown>): LazyNix<T>;
  /** Force and stringify the underlying Nix expression. */
  toString(): string;
}

declare type LazyNixProps<T> = {
  readonly [K in keyof T]: T[K] extends (...args: infer A) => infer R
    ? (...args: A) => LazyNix<R>
    : LazyNix<T[K]>;
};

declare type LazyNix<T = NixValue> =
  LazyNixBase<T> &
  (T extends object ? LazyNixProps<T> : {}) &
  { readonly [key: string]: LazyNix<NixValue> } &
  ((...args: ReadonlyArray<unknown>) => LazyNix<NixValue>);

declare type NixLib = {
  readonly licenses: { readonly [name: string]: LazyNix<NixLicense> };
  readonly maintainers: { readonly [name: string]: LazyNix<NixMaintainer> };
} & {
  readonly [key: string]: LazyNix<unknown>;
};

declare type NixStdenv = {
  readonly mkDerivation: (args: NixDerivationArgs) => LazyNix<NixDerivation>;
} & {
  readonly [key: string]: LazyNix<unknown>;
};

declare type Nixpkgs = {
  readonly lib: NixLib;
  readonly stdenv: NixStdenv;
  readonly fetchurl: (args: {
    readonly url: string;
    readonly hash?: string;
    readonly sha256?: string;
  }) => LazyNix<NixSource>;
  readonly fetchFromGitHub: (args: {
    readonly owner: string;
    readonly repo: string;
    readonly rev: string;
    readonly hash?: string;
    readonly sha256?: string;
  }) => LazyNix<NixSource>;
} & {
  readonly [pkg: string]: LazyNix<NixDerivation>;
};

declare interface ImportNixOptions {
  readonly attr?: string;
}

declare interface NixpkgsOptions {
  readonly system?: NixSystem;
  readonly attr?: string;
  readonly config?: Record<string, unknown>;
  readonly overlays?: ReadonlyArray<unknown>;
}

declare interface FlakeOptions {
  readonly system?: NixSystem;
  readonly attr?: string;
}

declare interface TyvixNamespace {
  readonly eval: typeof evalNix;
  readonly import: typeof importNix;
  readonly flake: typeof importFlake;
  readonly fetch: typeof fetchSource;
  readonly lazy: typeof lazyNix;
  readonly isLazy: typeof isLazyNix;
  readonly pkgs: typeof nixpkgs;
  readonly system: NixSystem;
  readonly toNix: typeof toNix;
  readonly nixQuote: (value: string) => string;
  readonly toObject: typeof mapToObject;
}

/** Evaluate a Nix expression via `quenixd` and bridge the result to Tyvix. */
declare function evalNix<T = NixValue>(expr: string): T;

/** Import a local `.nix` path or remote flake/source reference via `quenixd`. */
declare function importNix<T = NixValue>(
  spec: FlakeRef,
  args?: Record<string, unknown> | null,
  options?: ImportNixOptions
): T;

/** Fetch a source tree from GitHub, GitLab, SourceHut, Git, Hg, tarball, or path. */
declare function fetchSource(ref: FlakeRef): NixAttrSet<NixValue>;
declare function fetchTree(ref: FlakeRef): NixAttrSet<NixValue>;

/** Evaluate a flake installable (`ref#attr.path`). */
declare function importFlake<T = NixValue>(
  installable: string,
  options?: FlakeOptions
): T;
declare function getFlake<T = NixValue>(
  installable: string,
  options?: FlakeOptions
): T;

/** Wrap a Nix expression string in a lazy `Proxy` handle. */
declare function lazyNix<T = NixValue>(expr: string): LazyNix<T>;

/** Narrow a value to a lazy Tyvix handle. */
declare function isLazyNix(value: unknown): value is LazyNix<unknown>;

/** Import `nixpkgs` lazily (or eagerly when `options.attr` is provided). */
declare function nixpkgs(ref?: FlakeRef): LazyNix<Nixpkgs>;
declare function nixpkgs(ref: FlakeRef, options: Omit<NixpkgsOptions, "attr">): LazyNix<Nixpkgs>;
declare function nixpkgs<T = NixValue>(
  ref: FlakeRef,
  options: NixpkgsOptions & { readonly attr: string }
): T;

/** Serialize a Tyvix/JS value (including lazy handles) into a safe Nix expression. */
declare function toNix(value: unknown): string;

/** Convert `Map` / `LazyNix` values into plain JSON-compatible JS objects. */
declare function mapToObject<T>(value: T): NixToJson<T>;

/** Primary Tyvix runtime namespace. */
declare const tyvix: TyvixNamespace;

/** Backwards-compatible alias for `tyvix`. */
declare const quenix: TyvixNamespace;
