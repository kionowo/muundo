package sample

type Coordinator struct {
	tenantID string
}

func (c *Coordinator) BuildKey(methodsKey string) string {
	partsHash := digest(methodsKey)
	cacheKey := join(c.tenantID, methodsKey, partsHash)
	return cacheKey
}
