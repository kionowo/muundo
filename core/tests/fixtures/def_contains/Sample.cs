class Coordinator
{
    private string tenantId = "";

    string BuildKey(string methodsKey)
    {
        string partsHash = Digest(methodsKey);
        string cacheKey = this.tenantId + ":" + methodsKey + ":" + partsHash;
        return cacheKey;
    }
}
