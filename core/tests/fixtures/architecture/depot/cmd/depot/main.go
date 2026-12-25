// Command depot wires the parts together.
package main

import (
	"example.com/depot/batch"
	"example.com/depot/web"
)

func main() {
	batch.Run(web.OnDone)
}
