package com.lib.web;

/** An object of unknown class, cast to the store's. */
public class Cast {
    public String peek(Object o) {
        return ((com.lib.service.store.BookStore) o).all();
    }
}
