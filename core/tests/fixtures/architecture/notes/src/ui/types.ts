// Only a type crosses here.
import type { NoteStore } from "../api/repo/notes";

export function describe(store: NoteStore): string {
  return typeof store;
}
