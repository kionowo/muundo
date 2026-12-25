package com.lib.web;

import com.lib.service.store.BookStore;

/** An admin page that reached past the service. */
public class Admin {
    public String everything() {
        return new BookStore().all();
    }
}
