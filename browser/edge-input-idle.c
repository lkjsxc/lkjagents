/* Exit successfully only after the Wayland seat reports uninterrupted input inactivity. */
#include <signal.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <wayland-client.h>

static struct wl_seat *seat;
static struct wl_proxy *notifier;
static unsigned seats;

static const struct wl_message notification_events[] = {
    {"idled", "", NULL}, {"resumed", "", NULL},
};
static const struct wl_interface notification_interface = {
    "ext_idle_notification_v1", 2, 0, NULL, 2, notification_events,
};
static const struct wl_interface *notification_args[] = {
    &notification_interface, NULL, &wl_seat_interface,
};
static const struct wl_message notifier_requests[] = {
    {"destroy", "", NULL},
    {"get_idle_notification", "nuo", notification_args},
    {"get_input_idle_notification", "2nuo", notification_args},
};
static const struct wl_interface notifier_interface = {
    "ext_idle_notifier_v1", 2, 3, notifier_requests, 0, NULL,
};

static void global(void *data, struct wl_registry *registry, uint32_t name,
                   const char *interface, uint32_t version)
{
    if (!strcmp(interface, "wl_seat") && ++seats == 1)
        seat = wl_registry_bind(registry, name, &wl_seat_interface, 1);
    if (!strcmp(interface, notifier_interface.name) && version >= 2)
        notifier = wl_registry_bind(registry, name, &notifier_interface, 2);
}

static void global_remove(void *data, struct wl_registry *registry, uint32_t name) {}
static const struct wl_registry_listener registry_events = {global, global_remove};

static void idled(void *data, struct wl_proxy *notification) { *(bool *)data = true; }
static void resumed(void *data, struct wl_proxy *notification) { *(bool *)data = false; }
static const struct {
    void (*idled)(void *, struct wl_proxy *);
    void (*resumed)(void *, struct wl_proxy *);
} notification_callbacks = {idled, resumed};

int main(void)
{
    const unsigned idle_ms = 15000;
    bool idle = false;
    alarm(idle_ms / 1000 + 2);
    struct wl_display *display = wl_display_connect(NULL);
    if (!display)
        return EXIT_FAILURE;
    struct wl_registry *registry = wl_display_get_registry(display);
    if (wl_registry_add_listener(registry, &registry_events, NULL) < 0 ||
        wl_display_roundtrip(display) < 0 || seats != 1 || !seat || !notifier)
        return EXIT_FAILURE;
    struct wl_proxy *notification = wl_proxy_marshal_flags(
        notifier, 2, &notification_interface, 2, 0, NULL, idle_ms, seat);
    if (!notification || wl_proxy_add_listener(
        notification, (void (**)(void))&notification_callbacks, &idle) < 0)
        return EXIT_FAILURE;
    while (!idle && wl_display_dispatch(display) >= 0) {}
    wl_display_disconnect(display);
    return idle ? EXIT_SUCCESS : EXIT_FAILURE;
}
