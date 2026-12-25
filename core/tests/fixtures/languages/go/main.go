package main

import "example.com/app/lib"

// Sub embeds Base.
type Sub struct {
	lib.Base
}

func main() {
	lib.Helper(true)
}
