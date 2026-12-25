class Coordinator(private val tenantId: String) {
    fun buildKey(methodsKey: String): String {
        val partsHash = digest(methodsKey)
        val cacheKey = this.tenantId + ":" + methodsKey + ":" + partsHash
        return cacheKey
    }
}
