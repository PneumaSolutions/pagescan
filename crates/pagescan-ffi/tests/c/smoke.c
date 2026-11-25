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
    if (getenv("PAGESCAN_SANE_TEST") != NULL) {
        test_with_the_sane_test_scanner();
    }
    puts("ok");
    return 0;
}
