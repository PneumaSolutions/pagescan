/* Links the shared library and drives it through the generated header.
 * Without a scanner it checks error handling; with PAGESCAN_SANE_TEST set it
 * also scans SANE's virtual "test:0" device. Exit code 0 means success. */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "pagescan.h"

#define CHECK(condition)                                                     \
    do {                                                                     \
        if (!(condition)) {                                                  \
            fprintf(stderr, "%s:%d: check failed: %s (last error: %s)\n",    \
                    __FILE__, __LINE__, #condition, pagescan_last_error());  \
            exit(1);                                                         \
        }                                                                    \
    } while (0)

struct Seen {
    int pages;
    int page_done_events;
    int stop_after;
    size_t first_width;
};

static int32_t on_progress(PagescanProgressKind kind, int32_t value, void *user_data) {
    struct Seen *seen = user_data;
    (void)value;
    if (kind == PAGESCAN_PROGRESS_KIND_PAGE_DONE) {
        seen->page_done_events++;
    }
    return 0;
}

static int32_t on_page(size_t number, const PagescanPage *page, void *user_data) {
    struct Seen *seen = user_data;
    size_t length = 0;
    const uint8_t *pixels;
    seen->pages++;
    CHECK(number == (size_t)seen->pages);
    pixels = pagescan_page_pixels(page, &length);
    CHECK(pixels != NULL);
    CHECK(length == (size_t)pagescan_page_width(page) * pagescan_page_height(page) *
                        pagescan_page_channels(page));
    if (number == 1) {
        seen->first_width = pagescan_page_width(page);
    }
    /* A kept copy outlives the callback; the borrowed page must not be freed. */
    PagescanPage *copy = pagescan_page_clone(page);
    CHECK(copy != NULL);
    pagescan_page_free(copy);
    return seen->stop_after > 0 && seen->pages >= seen->stop_after;
}

struct Events {
    volatile int hold;       /* the first page waits until `release` is set */
    volatile int release;
    volatile int holding;
    int cancel_at;           /* cancel from the callback at this page */
    int pages;
    int progress;
    volatile int done;       /* read by the main thread while the callback sets it */
    int after_done;          /* events seen after Done: must stay 0 */
    PagescanStatus status;
    size_t delivered;
    char message[256];
};

static void on_event(const PagescanEvent *event, void *user_data) {
    struct Events *seen = user_data;
    if (seen->done) {
        seen->after_done++;
    }
    switch (pagescan_event_kind(event)) {
    case PAGESCAN_EVENT_KIND_PROGRESS:
        seen->progress++;
        break;
    case PAGESCAN_EVENT_KIND_PAGE: {
        const PagescanPage *page = pagescan_event_page(event);
        seen->pages++;
        CHECK(page != NULL && pagescan_page_width(page) > 0);
        CHECK(pagescan_event_page_number(event) == (size_t)seen->pages);
        if (seen->hold && seen->pages == 1) {
            seen->holding = 1;
            while (!seen->release) {
            }
        }
        if (seen->cancel_at > 0 && seen->pages == seen->cancel_at) {
            pagescan_scan_cancel(pagescan_event_scan(event));
        }
        break;
    }
    case PAGESCAN_EVENT_KIND_DONE:
        seen->done++;
        seen->status = pagescan_event_status(event);
        seen->delivered = pagescan_event_delivered(event);
        strncpy(seen->message, pagescan_event_message(event), sizeof seen->message - 1);
        break;
    default:
        break;
    }
}

static void test_events_without_a_scanner(void) {
    PagescanOptions *options = NULL;
    PagescanScan *scan = (PagescanScan *)1;
    struct Events seen;

    memset(&seen, 0, sizeof seen);
    CHECK(pagescan_options_new("nothing", &options) == PAGESCAN_STATUS_OK);
    CHECK(pagescan_start_scan(options, NULL, &seen, &scan) == PAGESCAN_STATUS_INVALID_ARGUMENT);
    CHECK(scan == NULL);
    CHECK(pagescan_start_scan(NULL, on_event, &seen, &scan) == PAGESCAN_STATUS_INVALID_ARGUMENT);
    CHECK(pagescan_start_scan(options, on_event, &seen, NULL) == PAGESCAN_STATUS_INVALID_ARGUMENT);
    /* A bad DPI is refused at once: no handle, no callback. */
    CHECK(pagescan_options_set_dpi(options, 10) == PAGESCAN_STATUS_OK);
    CHECK(pagescan_start_scan(options, on_event, &seen, &scan) == PAGESCAN_STATUS_ERROR);
    CHECK(scan == NULL && seen.done == 0);
    CHECK(strstr(pagescan_last_error(), "DPI") != NULL);
    /* NULL is harmless everywhere. */
    pagescan_scan_cancel(NULL);
    pagescan_scan_wait(NULL);
    pagescan_scan_free(NULL);
    CHECK(!pagescan_scan_is_done(NULL));
    CHECK(pagescan_event_kind(NULL) == PAGESCAN_EVENT_KIND_UNKNOWN);
    CHECK(pagescan_event_page(NULL) == NULL && pagescan_event_scan(NULL) == NULL);
    CHECK(pagescan_event_message(NULL)[0] == 0);
    pagescan_options_free(options);
}

static void test_events_with_the_sane_test_scanner(void) {
    PagescanOptions *options = NULL;
    PagescanScan *scan = NULL;
    PagescanScan *second = NULL;
    PagescanScan *first = NULL;
    struct Events seen;

    CHECK(pagescan_options_new("test:0", &options) == PAGESCAN_STATUS_OK);
    CHECK(pagescan_options_set_source(options, PAGESCAN_SOURCE_FEEDER, NULL) == PAGESCAN_STATUS_OK);
    CHECK(pagescan_options_set_dpi(options, 75) == PAGESCAN_STATUS_OK);
    CHECK(pagescan_options_set_color(options, PAGESCAN_COLOR_GRAY) == PAGESCAN_STATUS_OK);

    /* A whole feeder run: ten pages, then one Done. */
    memset(&seen, 0, sizeof seen);
    CHECK(pagescan_start_scan(options, on_event, &seen, &scan) == PAGESCAN_STATUS_OK);
    pagescan_scan_wait(scan);
    CHECK(pagescan_scan_is_done(scan));
    CHECK(seen.done == 1 && seen.after_done == 0);
    CHECK(seen.status == PAGESCAN_STATUS_OK && seen.message[0] == 0);
    CHECK(seen.pages == 10 && seen.delivered == 10 && seen.progress > 0);
    pagescan_scan_free(scan);

    /* Cancelled from inside the callback: CANCELLED, not an error. */
    memset(&seen, 0, sizeof seen);
    seen.cancel_at = 3;
    CHECK(pagescan_start_scan(options, on_event, &seen, &scan) == PAGESCAN_STATUS_OK);
    pagescan_scan_wait(scan);
    CHECK(seen.done == 1 && seen.status == PAGESCAN_STATUS_CANCELLED);
    CHECK(seen.delivered >= 3 && seen.delivered < 10 && seen.delivered == (size_t)seen.pages);
    pagescan_scan_free(scan);

    /* A second scan while one runs is refused at once, and a cancel through
     * the first handle reaches only the first. */
    memset(&seen, 0, sizeof seen);
    seen.hold = 1;
    CHECK(pagescan_start_scan(options, on_event, &seen, &scan) == PAGESCAN_STATUS_OK);
    while (!seen.holding) {
    }
    CHECK(pagescan_start_scan(options, on_event, &seen, &second) == PAGESCAN_STATUS_ERROR);
    CHECK(second == NULL && strstr(pagescan_last_error(), "already running") != NULL);
    CHECK(!pagescan_scan_is_done(scan));
    pagescan_scan_cancel(scan);
    seen.release = 1;
    pagescan_scan_wait(scan);
    CHECK(seen.done == 1 && seen.status == PAGESCAN_STATUS_CANCELLED);
    /* Kept: its cancel must not reach the scans below. */
    first = scan;

    /* The old handle's cancel does nothing to a later scan. */
    CHECK(pagescan_options_set_source(options, PAGESCAN_SOURCE_FLATBED, NULL) == PAGESCAN_STATUS_OK);
    memset(&seen, 0, sizeof seen);
    CHECK(pagescan_start_scan(options, on_event, &seen, &scan) == PAGESCAN_STATUS_OK);
    pagescan_scan_cancel(first);
    pagescan_scan_wait(scan);
    CHECK(seen.status == PAGESCAN_STATUS_OK && seen.pages == 1);
    pagescan_scan_free(scan);
    pagescan_scan_free(first);

    /* Freeing a handle mid-scan does not stop the scan: it still finishes,
     * with its Done event, and the callback and user_data stay in use. */
    memset(&seen, 0, sizeof seen);
    CHECK(pagescan_start_scan(options, on_event, &seen, &scan) == PAGESCAN_STATUS_OK);
    pagescan_scan_free(scan);
    while (!seen.done) {
    }
    CHECK(seen.status == PAGESCAN_STATUS_OK && seen.pages == 1);
    pagescan_options_free(options);
    CHECK(pagescan_stuck_driver_threads() == 0);
}

static void test_without_a_scanner(void) {
    PagescanOptions *options = NULL;
    PagescanResult *result = NULL;

    CHECK(strlen(pagescan_version()) > 0);
    /* The header and the library are the same version. */
    CHECK(strcmp(pagescan_version(), PAGESCAN_VERSION_STRING) == 0);
    CHECK(pagescan_version_number() == PAGESCAN_VERSION_NUMBER);
    /* NULL is refused, not dereferenced; freeing NULL is fine. */
    CHECK(pagescan_list_scanners(NULL) == PAGESCAN_STATUS_INVALID_ARGUMENT);
    CHECK(strstr(pagescan_last_error(), "NULL") != NULL);
    CHECK(pagescan_options_new(NULL, &options) == PAGESCAN_STATUS_INVALID_ARGUMENT);
    CHECK(options == NULL);
    pagescan_options_free(NULL);
    pagescan_devices_free(NULL);
    pagescan_result_free(NULL);
    pagescan_page_free(NULL);
    pagescan_buffer_free(NULL);

    CHECK(pagescan_options_new("nothing", &options) == PAGESCAN_STATUS_OK);
    CHECK(pagescan_options_set_color(options, 42) == PAGESCAN_STATUS_INVALID_ARGUMENT);
    CHECK(pagescan_options_set_dpi(options, 10) == PAGESCAN_STATUS_OK);
    /* A bad DPI is a scan error, with an empty result to free. */
    CHECK(pagescan_scan(options, NULL, NULL, NULL, &result) == PAGESCAN_STATUS_ERROR);
    CHECK(strstr(pagescan_last_error(), "DPI") != NULL);
    CHECK(result != NULL && pagescan_result_page_count(result) == 0);
    pagescan_result_free(result);
    pagescan_options_free(options);
}

static void test_with_the_sane_test_scanner(void) {
    PagescanDevices *devices = NULL;
    PagescanOptions *options = NULL;
    PagescanResult *result = NULL;
    struct Seen seen = {0, 0, 0, 0};
    size_t i, found = (size_t)-1;
    uint8_t *png = NULL;
    size_t png_length = 0;

    CHECK(pagescan_list_scanners(&devices) == PAGESCAN_STATUS_OK);
    for (i = 0; i < pagescan_devices_count(devices); i++) {
        if (strcmp(pagescan_devices_id(devices, i), "test:0") == 0) {
            found = i;
        }
    }
    CHECK(found != (size_t)-1);
    CHECK(pagescan_devices_source_count(devices, found) == 2);
    CHECK(pagescan_devices_source_kind(devices, found, 0) == PAGESCAN_SOURCE_FLATBED);
    CHECK(pagescan_devices_source_kind(devices, found, 1) == PAGESCAN_SOURCE_FEEDER);
    CHECK(pagescan_devices_id(devices, 9999) == NULL);

    CHECK(pagescan_options_new(pagescan_devices_id(devices, found), &options) == PAGESCAN_STATUS_OK);
    pagescan_devices_free(devices); /* the ID was copied */
    CHECK(pagescan_options_set_source(options, PAGESCAN_SOURCE_FEEDER, NULL) == PAGESCAN_STATUS_OK);
    CHECK(pagescan_options_set_dpi(options, 75) == PAGESCAN_STATUS_OK);
    CHECK(pagescan_options_set_color(options, PAGESCAN_COLOR_GRAY) == PAGESCAN_STATUS_OK);

    /* Kept pages: no page callback. */
    CHECK(pagescan_scan(options, on_progress, NULL, &seen, &result) == PAGESCAN_STATUS_OK);
    CHECK(pagescan_result_page_count(result) == 10);
    CHECK(seen.page_done_events == 10);
    CHECK(pagescan_page_encode_png(pagescan_result_page(result, 0), &png, &png_length) ==
          PAGESCAN_STATUS_OK);
    CHECK(png_length > 8 && memcmp(png, "\x89PNG", 4) == 0);
    pagescan_buffer_free(png);
    pagescan_result_free(result);
    result = NULL;

    /* Streamed pages, and a callback that cancels after three. */
    memset(&seen, 0, sizeof seen);
    seen.stop_after = 3;
    CHECK(pagescan_scan(options, NULL, on_page, &seen, &result) == PAGESCAN_STATUS_CANCELLED);
    CHECK(pagescan_result_delivered(result) >= 3 && pagescan_result_delivered(result) < 10);
    CHECK(pagescan_result_page_count(result) == 0);
    pagescan_result_free(result);

    /* The library works again after a cancel. */
    memset(&seen, 0, sizeof seen);
    CHECK(pagescan_scan(options, NULL, on_page, &seen, NULL) == PAGESCAN_STATUS_OK);
    CHECK(seen.pages == 10);
    pagescan_options_free(options);
    CHECK(pagescan_stuck_driver_threads() == 0);
}

int main(void) {
    test_without_a_scanner();
    test_events_without_a_scanner();
    if (getenv("PAGESCAN_SANE_TEST") != NULL) {
        test_with_the_sane_test_scanner();
        test_events_with_the_sane_test_scanner();
    }
    puts("ok");
    return 0;
}
