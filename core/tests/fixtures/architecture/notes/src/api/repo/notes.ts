// The repository: the one place allowed to write SQL.
export function listNotes(): string {
  return "SELECT id, body FROM notes";
}

export function deleteNote(id: number): string {
  return "DELETE FROM notes WHERE id = " + id;
}

export class NoteStore {
  all(): string {
    return listNotes();
  }
}
