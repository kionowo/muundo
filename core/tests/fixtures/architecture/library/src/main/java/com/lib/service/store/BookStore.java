package com.lib.service.store;

import java.sql.Connection;

/** The store: the one place allowed to write SQL and to hold a connection. */
public class BookStore {
    private Connection connection;

    public String all() {
        return "SELECT id, title FROM books";
    }

    public static int count() {
        return 0;
    }
}
