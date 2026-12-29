// Answers the viewer from the data embedded in the page, or from the local
// server that sent it.
(async () => {
  const note = document.getElementById("note");
  const served = MUUNDO.token !== undefined;
  const get = async (route, parameters = {}) => {
    const response = await fetch(`${route}?${new URLSearchParams({ ...parameters, token: MUUNDO.token })}`);
    if (!response.ok) throw new Error(`muundo view answered ${response.status}`);
    return response.json();
  };

  try {
    const graph = served ? await get("/graph") : MUUNDO.graph;
    const level = (id) => graph.levels.find((candidate) => candidate.id === id);
    // The viewer asks for the entities of a file; the server slices by unit.
    const unitOf = new Map((level("file")?.model.nodes ?? []).map((file) => [file.id, file.parentId]));
    const slices = new Map();

    const provider = {
      async loadLevel(levelId, parentId) {
        const unit = unitOf.get(parentId);
        const model = level(levelId).model;
        if (!served || levelId !== "entity" || unit === undefined) {
          const empty = parentId !== undefined && !model.nodes.some((node) => node.parentId === parentId);
          note.textContent = empty ? "Nothing of this file is in the page: it is past the entity budget." : "";
          return model;
        }
        if (!slices.has(unit)) slices.set(unit, await get("/level/entity", { parent: unit }));
        const slice = slices.get(unit);
        const cut = slice.provenance.attributes.slice;
        note.textContent =
          cut.shownEntityCount < cut.entityCount
            ? `${unit}: ${cut.shownEntityCount} of ${cut.entityCount} entities loaded (MUUNDO_GRAPH_MAX_ENTITIES).`
            : "";
        return slice;
      },
      async describe(ref) {
        if (served) return get("/describe", { ref: `${ref.type}:${ref.id}` });
        return Object.prototype.hasOwnProperty.call(MUUNDO.evidence, ref.id) ? MUUNDO.evidence[ref.id] : [];
      },
    };
    window.Elili.mount(document.getElementById("view"), { graph, provider });
  } catch (error) {
    note.textContent = `The graph could not be loaded: ${error.message}`;
  }
})();
