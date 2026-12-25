// The repository, loaded when first needed.
export async function later(): Promise<string> {
  const m = await import("../api/repo/notes");
  return m.listNotes();
}
