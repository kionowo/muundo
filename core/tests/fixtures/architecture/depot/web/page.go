// Package web renders pages, through the service.
package web

import (
	"example.com/depot/common"
	"example.com/depot/service"
)

// Title is the page title.
func Title() string {
	return "Depot"
}

// OnDone is handed to the batch as a callback.
func OnDone() {}

// Orders lists the orders through the service.
func Orders() string {
	return service.List()
}

// Price formats a price.
func Price(cents int64) string {
	return common.Money(cents)
}
