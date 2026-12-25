class Coordinator {
  buildKey(methodsKey) {
    const partsHash = digest(methodsKey);
    const cacheKey = `${this.tenantId}:${methodsKey}:${partsHash}`;
    return cacheKey;
  }
}
