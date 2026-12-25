package com.lib.web;

import static com.lib.service.store.BookStore.count;

/** A static import. */
public class Search {
    public int hits() {
        return count();
    }
}
