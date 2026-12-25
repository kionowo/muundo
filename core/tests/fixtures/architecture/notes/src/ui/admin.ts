// An admin page that cut two corners.
import * as repo from "../api/repo/notes";

export function purge(): string {
  return repo.deleteNote(1);
}

export function countUsers(): string {
  return "SELECT COUNT(*) FROM users";
}
