class Coordinator {
  tenantId: string = "";
  buildKey(methodsKey: string): string {
    const partsHash: string = digest(methodsKey);
    const cacheKey: string = `${this.tenantId}:${methodsKey}:${partsHash}`;
    return cacheKey;
  }
}
