/*
 * Browse Lite's WebKitGTK web process extension, loaded into every page process.
 *
 * WebKitGTK doesn't tell the browser which process shows which page, so per-tab memory
 * and freezing (both done by process on Windows too) would have nothing to act on. This
 * extension fills that gap:
 *
 *   - when a page is created in this process it sends "lite-pid" (u32 process id) to its
 *     view, so the browser can measure the process and freeze it;
 *   - on "lite-trim" it gives memory back (a full JavaScript garbage collection, then
 *     free heap pages returned to the system) and replies with "lite-pid", which the
 *     browser waits for before it stops the process;
 *   - if the browser dies while this process is stopped (SIGSTOP), the kernel sends
 *     SIGCONT, so the process notices its connection is gone and exits instead of
 *     staying stopped forever.
 */

#include <malloc.h>
#include <signal.h>
#include <sys/prctl.h>
#include <unistd.h>

#include <webkit2/webkit-web-extension.h>

static WebKitUserMessage *pid_message(void)
{
    return webkit_user_message_new("lite-pid", g_variant_new_uint32((guint32)getpid()));
}

static void trim(WebKitWebPage *page)
{
    /* Deprecated in newer WebKitGTK, still the only way to reach the page's JavaScript. */
    G_GNUC_BEGIN_IGNORE_DEPRECATIONS
    WebKitFrame *frame = webkit_web_page_get_main_frame(page);
    JSGlobalContextRef js = frame ? webkit_frame_get_javascript_global_context(frame) : NULL;
    G_GNUC_END_IGNORE_DEPRECATIONS
    if (js)
        JSGarbageCollect(js);
    malloc_trim(0);
}

static gboolean on_message(WebKitWebPage *page, WebKitUserMessage *message, gpointer data)
{
    (void)data;
    if (g_strcmp0(webkit_user_message_get_name(message), "lite-trim") != 0)
        return FALSE;
    trim(page);
    webkit_user_message_send_reply(message, pid_message());
    return TRUE;
}

static void on_page_created(WebKitWebExtension *extension, WebKitWebPage *page, gpointer data)
{
    (void)extension;
    (void)data;
    g_signal_connect(page, "user-message-received", G_CALLBACK(on_message), NULL);
    webkit_web_page_send_message_to_view(page, pid_message(), NULL, NULL, NULL);
}

G_MODULE_EXPORT void webkit_web_extension_initialize(WebKitWebExtension *extension)
{
    prctl(PR_SET_PDEATHSIG, SIGCONT);
    g_signal_connect(extension, "page-created", G_CALLBACK(on_page_created), NULL);
}
