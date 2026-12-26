// Run with ./script/macos/test_window_key_focus. AppKit needs the process main thread.
#import "app.h"
#import "host_view.h"

extern NSWindow *create_warp_nswindow(NSRect, id, BOOL, uint8, BOOL);

// Use the normal WarpHostView text input path with counters at the Rust callback boundary.
@interface KeyProbe : WarpHostView
@end

@implementation KeyProbe
- (BOOL)readyForWarp {
    return YES;
}
@end

static NSUInteger keyDowns;
static NSUInteger insertions;

BOOL warp_handle_view_event(WarpHostView *view, NSEvent *event, BOOL composing) {
    if (event.type == NSEventTypeKeyDown) keyDowns++;
    return NO;
}

void warp_handle_insert_text(WarpHostView *view, NSString *text) {
    assert([text isEqualToString:@"a"]);
    insertions++;
}

static void typeCharacter(NSWindow *window) {
    [window sendEvent:[NSEvent keyEventWithType:NSEventTypeKeyDown
                                             location:NSZeroPoint
                                        modifierFlags:0
                                            timestamp:NSProcessInfo.processInfo.systemUptime
                                         windowNumber:window.windowNumber
                                              context:nil
                                           characters:@"a"
                          charactersIgnoringModifiers:@"a"
                                            isARepeat:NO
                                              keyCode:0]];
}

int main(void) {
    @autoreleasepool {
        [NSApplication sharedApplication];
        NSRect frame = NSMakeRect(0, 0, 800, 600);
        NSWindow *window = create_warp_nswindow(frame, nil, YES, 0, YES);
        KeyProbe *host = [[KeyProbe alloc] initWithFrame:frame
                                             metalDevice:nil
                                      enableTitlebarDrag:YES
                                                testMode:YES];
        window.contentView = host;
        [window makeFirstResponder:host];
        typeCharacter(window);
        assert(keyDowns == 1 && insertions == 1);

        NSTextField *field = [[NSTextField alloc] initWithFrame:frame];
        [host addSubview:field];
        [window makeFirstResponder:field];
        typeCharacter(window);
        assert([field.stringValue isEqualToString:@"a"]);
        assert(keyDowns == 1 && insertions == 1);

        [field removeFromSuperview];
        assert(window.firstResponder == window);
        typeCharacter(window);
        printf("Warp host received %lu key downs and %lu text insertions (expected 2 each)\n",
               (unsigned long)keyDowns, (unsigned long)insertions);
        return keyDowns == 2 && insertions == 2 && window.firstResponder == host ? 0 : 1;
    }
}

// The standalone test links the native window and host without the Rust app.
void warp_dealloc_window(id window) {}
void warp_app_window_moved(id window, NSRect rect) {}
void warp_dispatch_standard_action(id window, NSInteger tag) {}
void warp_open_panel_file_selected(id urls, void *callback) {}
void warp_save_panel_file_selected(id url, void *callback) {}
BOOL warp_app_should_close_window(id app, id window) { return YES; }
BOOL warp_app_are_key_bindings_disabled_for_window(id app, id window) { return NO; }
BOOL warp_app_has_binding_for_keystroke(id app, id event) { return NO; }
BOOL warp_app_has_custom_action_for_keystroke(id app, id event) { return NO; }
void warp_app_window_will_close(id app, id window) {}
void warp_view_did_change_backing_properties(WarpHostView *view, BOOL async) {}
void warp_view_set_frame_size(WarpHostView *view, NSSize size, BOOL async) {}
void warp_update_layer(WarpHostView *view) {}
BOOL warp_handle_first_mouse_event(WarpHostView *view, NSEvent *event) { return NO; }
void warp_update_ime_state(WarpHostView *view, BOOL active) {}
void warp_handle_drag_and_drop(WarpHostView *view, NSArray *files, NSPoint point) {}
void warp_handle_file_drag(WarpHostView *view, NSPoint point) {}
void warp_handle_file_drag_exit(WarpHostView *view) {}
NSRect warp_ime_position(WarpHostView *view, NSRect *range) { return NSZeroRect; }
id warp_get_accessibility_contents(WarpHostView *view) { return nil; }
void warp_marked_text_updated(WarpHostView *view, NSString *text, NSRange range) {}
void warp_marked_text_cleared(WarpHostView *view) {}
