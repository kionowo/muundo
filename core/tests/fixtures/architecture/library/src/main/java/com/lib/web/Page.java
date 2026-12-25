package com.lib.web;

import com.lib.common.Fmt;
import com.lib.service.Catalog;

/** The web layer, through the service. */
public class Page {
    public String title() {
        return "Library";
    }

    public static void onDone() {}

    public String books() {
        return new Catalog().list();
    }

    public String price(long cents) {
        return Fmt.money(cents);
    }
}
