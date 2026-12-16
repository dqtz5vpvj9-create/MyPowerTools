// Exercise the actual menu library in an isolated accessory on a macOS CI runner.
// The callback is a recorder. It never starts or closes the user's application.
#import <Cocoa/Cocoa.h>
#include <assert.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

extern "C" {
void mpt_run_status_application(void);
void mpt_stop_status_application(void);
void *mpt_status_item_create(const char *, const char *, const char *, void (*)(void *, const char *), void *);
void mpt_status_item_destroy(void *);
}

@protocol MenuInspector
@property(nonatomic, readonly) NSStatusItem *statusItem;
@end

static int selected = 0;
static void recordAction(void *, const char *action) {
    assert(strcmp(action, "open-shell") == 0);
    selected++;
}

int main() {
    @autoreleasepool {
        // Match the managed Runner, including the off-main call into the library.
        dispatch_async(dispatch_get_global_queue(QOS_CLASS_DEFAULT, 0), ^{
            const char *menu = R"json([{"id":"open-shell","label":"Open","isDefault":true},{"id":"mac-memory","label":"Memory usage"},{"id":"exit-application","label":"Exit","separatorBefore":true}])json";
            void *handle = mpt_status_item_create("MPT menu test", "", menu, recordAction, nullptr);
            assert(handle);
            dispatch_sync(dispatch_get_main_queue(), ^{
                id<MenuInspector> host = (__bridge id<MenuInspector>)handle;
                NSMenu *mainMenu = host.statusItem.menu;
                assert(mainMenu.numberOfItems == 4 && [mainMenu itemAtIndex:2].isSeparatorItem);
                NSMenu *usage = [mainMenu itemAtIndex:1].submenu;
                assert(usage.delegate != nil);
                for (int i = 0; i < 3; ++i) {
                    [usage.delegate menuNeedsUpdate:usage];
                    // Header, separator, this process, separator, closed indicator.
                    if (usage.numberOfItems != 5) {
                        fprintf(stderr, "Probe saw %ld items, header: %s\n", (long)usage.numberOfItems,
                                usage.itemArray.firstObject.title.UTF8String ?: "(none)");
                    }
                    assert(usage.numberOfItems == 5);
                    assert([[usage itemAtIndex:0].title containsString:@"MiB"]);
                    NSString *pid = [NSString stringWithFormat:@"%d", getpid()];
                    assert([[usage itemAtIndex:2].title containsString:pid]);
                    assert(![usage itemAtIndex:4].enabled);
                }
                assert(selected == 0);
                [mainMenu performActionForItemAtIndex:0];
                assert(selected == 1);
            });
            mpt_status_item_destroy(handle);
            mpt_stop_status_application();
        });
        mpt_run_status_application();
        assert(selected == 1);
        puts("AppKit menu opened three memory snapshots and delivered the open callback.");
    }
    return 0;
}
