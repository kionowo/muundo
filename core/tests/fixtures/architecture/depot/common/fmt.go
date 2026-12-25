// Package common formats what every part of the depot shows.
package common

import "fmt"

// Money writes cents as an amount.
func Money(cents int64) string {
	return fmt.Sprintf("%.2f", float64(cents)/100)
}
