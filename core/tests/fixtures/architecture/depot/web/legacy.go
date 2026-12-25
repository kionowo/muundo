package web

import "example.com/depot/service/store"

// Legacy embeds the store, the way Go inherits.
type Legacy struct {
	store.OrderStore
}
