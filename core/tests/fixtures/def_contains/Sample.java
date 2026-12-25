class Coordinator {
    String tenantId;

    String buildKey(String methodsKey) {
        String partsHash = digest(methodsKey);
        String cacheKey = this.tenantId + ":" + methodsKey + ":" + partsHash;
        return cacheKey;
    }
}
