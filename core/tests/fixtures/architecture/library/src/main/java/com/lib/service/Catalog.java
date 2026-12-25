package com.lib.service;

import com.lib.service.store.BookStore;

/** The service the web layer is meant to use. */
public class Catalog {
    private final BookStore store = new BookStore();

    public String list() {
        return store.all();
    }
}
