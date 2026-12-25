// The UI: talks to the API over HTTP, and once through its barrel.
import { formatDate } from "../lib/format";
import { listNotes } from "../api";

export function renderTitle(): string {
  return "Notes";
}

export function onDone(): void {}

export async function showNotes(): Promise<Response> {
  return fetch("/api/notes");
}

export function stamp(): string {
  return formatDate(new Date());
}

export function shortcut(): string {
  return listNotes();
}
