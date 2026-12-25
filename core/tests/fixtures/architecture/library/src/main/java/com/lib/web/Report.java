package com.lib.web;

/** No import: the store's name written out in full. */
public class Report {
    public int total() {
        return com.lib.service.store.BookStore.count();
    }
}
