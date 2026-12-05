/** Why a diff side has no text; "absent" means added or deleted. */
export type DiffSideState =
  "text" | "absent" | "binary" | "too_large" | "unreadable";
export interface Preview {
  path: string;
  before_state?: DiffSideState;
  after_state?: DiffSideState;
  original_path?: string | null;
  before: string | null;
  after: string | null;
}
