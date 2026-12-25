package com.lib.batch;

import java.sql.Connection;

import com.lib.web.Page;

/** Background jobs. */
public class Job {
    private Connection connection;

    public String heading() {
        return new Page().title();
    }

    public static void run(Runnable done) {
        done.run();
    }
}
