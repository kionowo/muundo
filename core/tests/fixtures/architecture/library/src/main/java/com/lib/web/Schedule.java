package com.lib.web;

import com.lib.batch.Job;

/** The web layer hands the batch a callback. */
public class Schedule {
    public void schedule() {
        Job.run(Page::onDone);
    }
}
