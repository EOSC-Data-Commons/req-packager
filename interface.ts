export type JsonPrimitive =
  | string
  | number
  | boolean
  | null;

export type JsonValue =
  | JsonPrimitive
  | JsonValue[]
  | { [key: string]: JsonValue };

/**
 * Launch request sent from request-packager to dispatcher.
 */
export interface VreLaunchRequest {
  tool: ToolMeta;
  input: LaunchInput;

  /**
   * Overrides the default runtime platform associated
   * with the resolved VRE type.
   */
  runtime_platform?: string;
}

/**
 * Tool definition consumed by the dispatcher.
 */
export interface ToolMeta {
  id: string;
  uri: string;
  name: string;
  description: string;
  version: string;

  /**
   * Tool types used by the dispatcher to resolve the VRE.
   *
   * Examples:
   *   "galaxy"
   *   "galaxy_workflow"
   *   "oscar"
   *   "binder"
   *   "egi-replay"
   *   "vip"
   *   "boutique"
   *   "scipion"
   *   "jupyter"
   *   "mddash"
   *   "sciencemesh"
   *   "cernbox"
   *   "mybinder"
   *   "binder-launcher"
   *   "rrp"
   */
  types: string[];

  slots: Slot[];

  /**
   * Coarse tool category used by the dispatcher.
   */
  kind: ToolKind;

  /**
   * Original tool metadata.
   *
   * The dispatcher preserves this as an opaque value in
   * the generated RO-Crate as `rawMetadata` when it is a
   * non-empty JSON object.
   */
  raw_metadata: JsonValue;
}

export type ToolKind =
  | "DatasetOnly"
  | "SlotsOnly"
  | "FilesOnly"
  | "SlotsAndFiles";

export interface Slot {
  id: string;
  name: string;
  slot_typ: SlotType;
  /**
   * Whether the slot is optional.
   */
  is_optional: boolean;
}

/**
 * Serialized values of the Rust `SlotTyp` enum.
 */
export type SlotType =
  | "float"
  | "bool"
  | "string"
  | "file"
  | "formal_parameter"
  | "unknown";

/**
 * User-provided launch inputs.
 *
 * The Rust implementation uses a map keyed by slot name.
 */
export interface LaunchInput {
  /**
   * Dataset associated with the launch request.
   * Serialized as a `Dataset` entity in the RO-Crate.
   */
  dataset: Dataset;

  slots: Record<string, SlotValue>;

  /**
   * Files not mapped to any slot (e.g. whole-dataset staging).
   * Serialized as `File` entities in the RO-Crate.
   */
  files: Record<string, FileEntry>;
}

export type SlotValue =
  | { Value: JsonValue }
  | { File: FileEntry };

export interface FileEntry {
  /**
   * URL from which the file can be downloaded.
   */
  download_url?: string;
  /**
   * Path/name of the file.
   *
   * Used as the RO-Crate File.name and as a fallback
   * identifier when download_url is unavailable.
   */
  path: string;
  is_dir: boolean;
  size_bytes: number;
  mime_type?: string;
  /**
   * Checksum value.
   *
   * Present in the FileEntry model, but the current
   * RO-Crate serializer does not emit it (no `sha256`
   * or `contentSize` field is produced).
   */
  checksum?: string;
  modified_at: string;
}

export interface Dataset {
  url: string;
  title: string;
  description: string;
}
