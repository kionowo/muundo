package com.lib.web;

import com.lib.service.store.*;

/** A wildcard import. */
public class Audit {
    public int books() {
        return BookStore.count();
    }
}
