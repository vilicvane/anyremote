#import "PrivateDisplayABI.h"
#import <objc/runtime.h>
#include <fcntl.h>
#include <math.h>
#include <signal.h>
#include <string.h>
#include <unistd.h>

static NSString *const BundleID = @"dev.anyremote.research.VirtualDisplayProbe";
static NSFileHandle *LogFile;
static NSLock *LogLock;
static NSUInteger LogSequence;
static volatile sig_atomic_t LogFD = -1;

static void HardDeadline(int signalNumber) {
    (void)signalNumber;
    static const char marker[] = "{\"event\":\"watchdog_exit\",\"code\":70,\"cleanup_verified\":false,\"source\":\"SIGALRM\"}\n";
    if (LogFD >= 0) (void)write((int)LogFD, marker, sizeof(marker) - 1);
    _exit(70);
}

static void Record(NSString *event, NSDictionary *fields) {
    [LogLock lock];
    NSMutableDictionary *record = [fields mutableCopy];
    record[@"event"] = event;
    record[@"sequence"] = @(++LogSequence);
    record[@"pid"] = @(getpid());
    record[@"uptime_seconds"] = @(NSProcessInfo.processInfo.systemUptime);
    record[@"unix_seconds"] = @(NSDate.date.timeIntervalSince1970);
    NSError *error = nil;
    NSData *json = [NSJSONSerialization dataWithJSONObject:record options:NSJSONWritingSortedKeys error:&error];
    NSMutableData *line = [json mutableCopy];
    [line appendBytes:"\n" length:1];
    BOOL written = json && [LogFile writeData:line error:&error];
    [LogLock unlock];

    if (!written) {
        fprintf(stderr, "VirtualDisplayProbe log failure: %s\n", error.description.UTF8String);
        // A failed evidence sink invalidates the run. Process exit drops its display connection.
        _Exit(74);
    }
}

static NSDictionary *RectFields(CGRect rect) {
    return @{@"x": @(rect.origin.x), @"y": @(rect.origin.y),
             @"width": @(rect.size.width), @"height": @(rect.size.height)};
}

static NSDictionary *DisplaySnapshot(void) {
    uint32_t count = 0;
    CGError result = CGGetOnlineDisplayList(0, NULL, &count);
    if (result != kCGErrorSuccess) return @{@"error": @(result)};

    uint32_t capacity = MAX(count, 1);
    CGDirectDisplayID *ids = calloc(capacity, sizeof(CGDirectDisplayID));
    if (!ids) return @{@"error": @"allocation_failed"};
    result = CGGetOnlineDisplayList(capacity, ids, &count);
    if (result != kCGErrorSuccess || count > capacity) {
        free(ids);
        return @{@"error": result != kCGErrorSuccess ? @(result) : @"display_list_changed_during_snapshot"};
    }

    NSMutableArray *displays = [NSMutableArray array];
    for (uint32_t index = 0; index < count; ++index) {
        CGDirectDisplayID display = ids[index];
        CGDisplayModeRef mode = CGDisplayCopyDisplayMode(display);
        NSMutableDictionary *item = [@{
            @"id": @(display), @"main": @(CGDisplayIsMain(display)),
            @"online": @(CGDisplayIsOnline(display)), @"active": @(CGDisplayIsActive(display)),
            @"builtin": @(CGDisplayIsBuiltin(display)), @"in_mirror_set": @(CGDisplayIsInMirrorSet(display)),
            @"mirrors_display": @(CGDisplayMirrorsDisplay(display)),
            @"bounds": RectFields(CGDisplayBounds(display)),
            @"pixels_wide": @(CGDisplayPixelsWide(display)), @"pixels_high": @(CGDisplayPixelsHigh(display))
        } mutableCopy];
        if (mode) {
            item[@"mode"] = @{@"width": @(CGDisplayModeGetWidth(mode)), @"height": @(CGDisplayModeGetHeight(mode)),
                @"pixel_width": @(CGDisplayModeGetPixelWidth(mode)), @"pixel_height": @(CGDisplayModeGetPixelHeight(mode)),
                @"refresh_hz": @(CGDisplayModeGetRefreshRate(mode))};
            CGDisplayModeRelease(mode);
        }
        [displays addObject:item];
    }
    free(ids);
    return @{@"main_display_id": @(CGMainDisplayID()), @"displays": displays};
}

static NSDictionary *FindDisplay(NSDictionary *snapshot, CGDirectDisplayID displayID) {
    for (NSDictionary *display in snapshot[@"displays"]) {
        if ([display[@"id"] unsignedIntValue] == displayID) return display;
    }
    return nil;
}

static NSArray *BaselineDifferences(NSDictionary *baseline, NSDictionary *snapshot, CGDirectDisplayID allowedID) {
    NSMutableArray *changes = [NSMutableArray array];
    if (snapshot[@"error"]) return @[@{@"snapshot_error": snapshot[@"error"]}];
    if (![snapshot[@"main_display_id"] isEqual:baseline[@"main_display_id"]]) [changes addObject:@"main_display_changed"];

    for (NSDictionary *before in baseline[@"displays"]) {
        NSDictionary *after = FindDisplay(snapshot, [before[@"id"] unsignedIntValue]);
        if (![before isEqual:after]) [changes addObject:@{@"existing_display_changed": before[@"id"]}];
    }
    for (NSDictionary *after in snapshot[@"displays"]) {
        CGDirectDisplayID displayID = [after[@"id"] unsignedIntValue];
        if (displayID != allowedID && !FindDisplay(baseline, displayID)) {
            [changes addObject:@{@"unexpected_display": @(displayID)}];
        }
    }
    return changes;
}

static BOOL SameABIType(const char *actual, const char *expected) {
    // Typed ObjC object names vary in method metadata; their ABI is the same pointer.
    // A block (@?) is deliberately not accepted as an ordinary object argument.
    if (!strcmp(expected, "@")) return actual[0] == '@' && actual[1] != '?';
    return !strcmp(actual, expected);
}

static BOOL CheckMethod(NSString *className, NSString *selectorName, const char *returnType, NSArray<NSString *> *arguments) {
    Class type = NSClassFromString(className);
    Method method = type ? class_getInstanceMethod(type, NSSelectorFromString(selectorName)) : NULL;
    BOOL accepted = method != NULL;
    NSMutableArray *actualArguments = [NSMutableArray array];
    char *actualReturn = method ? method_copyReturnType(method) : NULL;
    if (method) {
        accepted = SameABIType(actualReturn, returnType) && method_getNumberOfArguments(method) == arguments.count + 2;
        for (unsigned int index = 2; index < method_getNumberOfArguments(method); ++index) {
            char *actual = method_copyArgumentType(method, index);
            [actualArguments addObject:@(actual)];
            if (index - 2 >= arguments.count || !SameABIType(actual, arguments[index - 2].UTF8String)) accepted = NO;
            free(actual);
        }
    }
    Record(@"abi_check", @{@"class": className, @"selector": selectorName, @"accepted": @(accepted),
        @"actual_return": actualReturn ? @(actualReturn) : @"missing", @"expected_return": @(returnType),
        @"actual_arguments": actualArguments, @"expected_arguments": arguments});
    free(actualReturn);
    return accepted;
}

static BOOL CheckPrivateABI(void) {
    BOOL accepted = YES;
    for (NSString *name in @[@"CGVirtualDisplayDescriptor", @"CGVirtualDisplaySettings"]) {
        accepted = CheckMethod(name, @"init", @encode(id), @[]) && accepted;
    }
    for (NSString *selector in @[@"setName:", @"setDispatchQueue:"]) {
        accepted = CheckMethod(@"CGVirtualDisplayDescriptor", selector, @encode(void), @[@(@encode(id))]) && accepted;
    }
    for (NSString *selector in @[@"setMaxPixelsWide:", @"setMaxPixelsHigh:", @"setVendorID:", @"setProductID:", @"setSerialNum:"]) {
        accepted = CheckMethod(@"CGVirtualDisplayDescriptor", selector, @encode(void), @[@(@encode(unsigned int))]) && accepted;
    }
    accepted = CheckMethod(@"CGVirtualDisplayDescriptor", @"setSizeInMillimeters:", @encode(void), @[@(@encode(CGSize))]) && accepted;
    accepted = CheckMethod(@"CGVirtualDisplayMode", @"initWithWidth:height:refreshRate:", @encode(id),
                           @[@(@encode(unsigned int)), @(@encode(unsigned int)), @(@encode(CGFloat))]) && accepted;
    accepted = CheckMethod(@"CGVirtualDisplaySettings", @"setHiDPI:", @encode(void), @[@(@encode(unsigned int))]) && accepted;
    accepted = CheckMethod(@"CGVirtualDisplaySettings", @"setModes:", @encode(void), @[@(@encode(id))]) && accepted;
    accepted = CheckMethod(@"CGVirtualDisplay", @"initWithDescriptor:", @encode(id), @[@(@encode(id))]) && accepted;
    accepted = CheckMethod(@"CGVirtualDisplay", @"displayID", @encode(CGDirectDisplayID), @[]) && accepted;
    accepted = CheckMethod(@"CGVirtualDisplay", @"applySettings:", @encode(BOOL), @[@(@encode(id))]) && accepted;
    return accepted;
}

@interface VirtualDisplayProbe : NSObject <NSApplicationDelegate, NSWindowDelegate>
@property(nonatomic) NSTimeInterval duration;
@property(nonatomic) BOOL inspectOnly;
- (void)requestStop:(NSString *)reason code:(int)code;
- (void)displayChanged:(CGDirectDisplayID)display flags:(CGDisplayChangeSummaryFlags)flags;
@end

static void DisplayChanged(CGDirectDisplayID display, CGDisplayChangeSummaryFlags flags, void *context) {
    VirtualDisplayProbe *probe = (__bridge VirtualDisplayProbe *)context;
    dispatch_async(dispatch_get_main_queue(), ^{ [probe displayChanged:display flags:flags]; });
}

@implementation VirtualDisplayProbe {
    NSDictionary *_baseline;
    id<ARVirtualDisplay> _display;
    __weak id<ARVirtualDisplay> _releasedDisplay;
    CGDirectDisplayID _displayID;
    NSWindow *_window;
    NSTextField *_status;
    dispatch_source_t _termSource;
    dispatch_source_t _interruptSource;
    BOOL _callbackInstalled;
    BOOL _ready;
    BOOL _stopping;
    BOOL _releaseStarted;
    BOOL _deallocationLogged;
    int _exitCode;
}

- (void)finish {
    if (_callbackInstalled) CGDisplayRemoveReconfigurationCallback(DisplayChanged, (__bridge void *)self);
    if (!self.inspectOnly && !_ready && !_exitCode) _exitCode = 2;
    Record(@"exit", @{@"code": @(_exitCode), @"ready_observed": @(_ready), @"display_id": @(_displayID)});
    NSError *error = nil;
    if (![LogFile synchronizeAndReturnError:&error]) {
        fprintf(stderr, "VirtualDisplayProbe sync failure: %s\n", error.description.UTF8String);
        _Exit(74);
    }
    exit(_exitCode);
}

- (void)inspect:(NSString *)phase {
    NSDictionary *snapshot = DisplaySnapshot();
    BOOL deallocated = _releaseStarted && _releasedDisplay == nil;
    Record(@"display_snapshot", @{@"phase": phase, @"snapshot": snapshot, @"display_id": @(_displayID),
                                  @"release_started": @(_releaseStarted), @"object_deallocated": @(deallocated)});

    if (_releaseStarted) {
        if (deallocated && !_deallocationLogged) {
            _deallocationLogged = YES;
            Record(@"deallocation_observed", @{@"display_id": @(_displayID), @"snapshot": snapshot});
        }
        BOOL removed = !_displayID || (!snapshot[@"error"] && !FindDisplay(snapshot, _displayID));
        NSArray *differences = BaselineDifferences(_baseline, snapshot, 0);
        if (removed && deallocated && differences.count == 0) {
            Record(@"cleanup_verified", @{@"display_id": @(_displayID), @"baseline_restored": @YES, @"snapshot": snapshot});
            [self finish];
        }
        return;
    }
    if (_stopping || !_displayID) return;

    NSDictionary *created = FindDisplay(snapshot, _displayID);
    NSArray *differences = BaselineDifferences(_baseline, snapshot, _displayID);
    BOOL unsafe = differences.count > 0 || [created[@"main"] boolValue] ||
        [created[@"in_mirror_set"] boolValue] || [created[@"mirrors_display"] unsignedIntValue] != 0;
    if (unsafe) {
        Record(@"invariant_violation", @{@"existing_display_changes": differences, @"virtual_display": created ?: @{}});
        [self requestStop:@"display_invariant_changed" code:2];
        return;
    }

    NSDictionary *mode = created[@"mode"];
    BOOL matches = [created[@"active"] boolValue] && [mode[@"width"] unsignedIntegerValue] == 1280 &&
        [mode[@"height"] unsignedIntegerValue] == 720 && [mode[@"pixel_width"] unsignedIntegerValue] == 1280 &&
        [mode[@"pixel_height"] unsignedIntegerValue] == 720;
    if (matches && !_ready) {
        _ready = YES;
        _status.stringValue = [NSString stringWithFormat:@"Display %u: 1280 × 720 at 1×. Ends automatically; close this window to stop.", _displayID];
        Record(@"virtual_display_ready", @{@"display_id": @(_displayID), @"display": created, @"baseline_unchanged": @YES});
    } else if (_ready && !matches) {
        [self requestStop:@"ready_display_mode_changed" code:2];
    }
}

- (void)displayChanged:(CGDirectDisplayID)display flags:(CGDisplayChangeSummaryFlags)flags {
    Record(@"display_reconfiguration", @{@"display_id": @(display), @"flags": @(flags)});
    if (!(flags & kCGDisplayBeginConfigurationFlag)) [self inspect:@"reconfiguration_completed"];
}

- (void)releaseDisplay {
    Record(@"release_requested", @{@"display_id": @(_displayID), @"had_object": @(_display != nil)});
    _releaseStarted = YES;
    @autoreleasepool {
        _releasedDisplay = _display;
        _display = nil;
    }
    [self inspect:@"after_reference_release"];
    // Allow autoreleases and WindowServer removal notifications one event-loop turn.
    dispatch_async(dispatch_get_main_queue(), ^{ [self inspect:@"after_release_runloop_turn"]; });
    // A cleanup deadline bounds missing callbacks; it is not a display polling loop.
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 5 * NSEC_PER_SEC), dispatch_get_main_queue(), ^{
        [self inspect:@"cleanup_deadline"];
        self->_exitCode = self->_exitCode ?: 3;
        Record(@"cleanup_unverified", @{@"display_id": @(self->_displayID),
                                        @"object_deallocated": @(self->_releasedDisplay == nil),
                                        @"snapshot": DisplaySnapshot()});
        [self finish];
    });
}

- (void)requestStop:(NSString *)reason code:(int)code {
    if (code && !_exitCode) _exitCode = code;
    if (_stopping) return;
    _stopping = YES;
    _status.stringValue = @"Releasing the test display and checking the display list…";
    Record(@"stop_requested", @{@"reason": reason, @"code": @(_exitCode)});
    // Creation locals must leave scope before checking whether the display deallocated.
    dispatch_async(dispatch_get_main_queue(), ^{ [self releaseDisplay]; });
}

- (void)createDisplay {
    @try {
        Class descriptorClass = NSClassFromString(@"CGVirtualDisplayDescriptor");
        Class modeClass = NSClassFromString(@"CGVirtualDisplayMode");
        Class settingsClass = NSClassFromString(@"CGVirtualDisplaySettings");
        Class displayClass = NSClassFromString(@"CGVirtualDisplay");
        id<ARDisplayDescriptor> descriptor = [(id<ARDisplayDescriptor>)[descriptorClass alloc] init];
        id<ARDisplayMode> mode = [(id<ARDisplayMode>)[modeClass alloc] initWithWidth:1280 height:720 refreshRate:60];
        id<ARDisplaySettings> settings = [(id<ARDisplaySettings>)[settingsClass alloc] init];
        if (!descriptor || !mode || !settings) {
            [self requestStop:@"private_component_init_failed" code:1];
            return;
        }
        unsigned int serial = arc4random_uniform(UINT32_MAX - 1) + 1;
        [descriptor setDispatchQueue:dispatch_get_main_queue()];
        [descriptor setName:@"AnyRemote Research 1280x720"];
        [descriptor setMaxPixelsWide:1280];
        [descriptor setMaxPixelsHigh:720];
        [descriptor setSizeInMillimeters:CGSizeMake(338.67, 190.50)];
        [descriptor setVendorID:0x4152];
        [descriptor setProductID:0x0720];
        [descriptor setSerialNum:serial];
        [settings setHiDPI:0];
        [settings setModes:@[mode]];
        Record(@"create_requested", @{@"width": @1280, @"height": @720, @"scale": @1,
                                      @"refresh_hz": @60, @"serial": @(serial), @"vendor": @0x4152, @"product": @0x0720});
        _display = [(id<ARVirtualDisplay>)[displayClass alloc] initWithDescriptor:descriptor];
        if (!_display) {
            [self requestStop:@"virtual_display_init_failed" code:1];
            return;
        }
        _displayID = [_display displayID];
        if (!_displayID || FindDisplay(_baseline, _displayID)) {
            [self requestStop:@"invalid_or_reused_display_id" code:2];
            return;
        }
        BOOL applied = [_display applySettings:settings];
        Record(@"settings_applied", @{@"display_id": @(_displayID), @"result": @(applied)});
        if (!applied) {
            [self requestStop:@"apply_settings_failed" code:1];
            return;
        }
        [self inspect:@"after_apply_settings"];
        dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 5 * NSEC_PER_SEC), dispatch_get_main_queue(), ^{
            if (!self->_ready && !self->_stopping) {
                [self inspect:@"creation_deadline"];
                if (!self->_ready) [self requestStop:@"requested_mode_not_observed" code:2];
            }
        });
    } @catch (NSException *exception) {
        Record(@"private_api_exception", @{@"name": exception.name, @"reason": exception.reason ?: @""});
        [self requestStop:@"private_api_exception" code:1];
    }
}

- (void)applicationDidFinishLaunching:(NSNotification *)notification {
    (void)notification;
    _baseline = DisplaySnapshot();
    Record(@"baseline", @{@"snapshot": _baseline, @"requested_duration_seconds": @(self.duration), @"inspect_only": @(self.inspectOnly)});
    BOOL supported = CheckPrivateABI();
    if (self.inspectOnly) {
        _exitCode = supported && !_baseline[@"error"] ? 0 : 2;
        [self finish];
    }
    if (!supported || _baseline[@"error"] || ![_baseline[@"displays"] count] || ![_baseline[@"main_display_id"] unsignedIntValue]) {
        _exitCode = 2;
        Record(@"preflight_failed", @{@"reason": @"missing_display_baseline_or_private_abi"});
        [self finish];
    }
    for (NSRunningApplication *other in [NSRunningApplication runningApplicationsWithBundleIdentifier:BundleID]) {
        if (other.processIdentifier != getpid() && !other.terminated) {
            _exitCode = 2;
            Record(@"preflight_failed", @{@"reason": @"another_probe_instance", @"other_pid": @(other.processIdentifier)});
            [self finish];
        }
    }

    _window = [[NSWindow alloc] initWithContentRect:NSMakeRect(0, 0, 520, 150)
        styleMask:NSWindowStyleMaskTitled | NSWindowStyleMaskClosable backing:NSBackingStoreBuffered defer:NO];
    _window.title = @"AnyRemote Virtual Display Research";
    _window.releasedWhenClosed = NO;
    _window.delegate = self;
    _status = [NSTextField wrappingLabelWithString:@"Creating one temporary 1280 × 720 display…"];
    _status.frame = NSMakeRect(20, 35, 480, 90);
    _status.autoresizingMask = NSViewWidthSizable | NSViewHeightSizable;
    [_window.contentView addSubview:_status];
    [_window center];
    [_window orderFront:nil];

    CGError result = CGDisplayRegisterReconfigurationCallback(DisplayChanged, (__bridge void *)self);
    if (result != kCGErrorSuccess) {
        _exitCode = 2;
        Record(@"preflight_failed", @{@"reason": @"reconfiguration_callback_failed", @"error": @(result)});
        [self finish];
    }
    _callbackInstalled = YES;
    signal(SIGTERM, SIG_IGN);
    signal(SIGINT, SIG_IGN);
    _termSource = dispatch_source_create(DISPATCH_SOURCE_TYPE_SIGNAL, SIGTERM, 0, dispatch_get_main_queue());
    _interruptSource = dispatch_source_create(DISPATCH_SOURCE_TYPE_SIGNAL, SIGINT, 0, dispatch_get_main_queue());
    dispatch_source_set_event_handler(_termSource, ^{ [self requestStop:@"SIGTERM" code:0]; });
    dispatch_source_set_event_handler(_interruptSource, ^{ [self requestStop:@"SIGINT" code:0]; });
    dispatch_resume(_termSource);
    dispatch_resume(_interruptSource);

    // Request normal cleanup after the measurement interval. The independent SIGALRM
    // installed in main enforces process lifetime even if this main-queue block stalls.
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(self.duration * NSEC_PER_SEC)), dispatch_get_main_queue(), ^{
        [self requestStop:@"duration_complete" code:self->_ready ? 0 : 2];
    });
    [self createDisplay];
}

- (BOOL)windowShouldClose:(NSWindow *)sender {
    (void)sender;
    [self requestStop:@"window_close" code:0];
    return NO;
}

- (NSApplicationTerminateReply)applicationShouldTerminate:(NSApplication *)sender {
    (void)sender;
    [self requestStop:@"application_quit" code:0];
    return NSTerminateCancel;
}
@end

int main(int argc, const char *argv[]) {
    @autoreleasepool {
        NSTimeInterval duration = 20;
        BOOL inspectOnly = NO;
        NSString *output = [NSTemporaryDirectory() stringByAppendingPathComponent:@"anyremote-virtual-display"];
        for (int index = 1; index < argc; ++index) {
            NSString *option = @(argv[index]);
            if ([option isEqualToString:@"--help"]) {
                puts("VirtualDisplayProbe [--duration SECONDS (1...120)] [--output-dir PATH] [--inspect-only]");
                return 0;
            }
            if ([option isEqualToString:@"--inspect-only"]) { inspectOnly = YES; continue; }
            if (index + 1 >= argc) { fprintf(stderr, "Missing option value\n"); return 64; }
            NSString *value = @(argv[++index]);
            if ([option isEqualToString:@"--output-dir"]) {
                output = value;
            } else if ([option isEqualToString:@"--duration"]) {
                NSScanner *scanner = [NSScanner scannerWithString:value];
                if (![scanner scanDouble:&duration] || !scanner.isAtEnd || !isfinite(duration) || duration < 1 || duration > 120) {
                    fprintf(stderr, "Duration must be between 1 and 120 seconds\n");
                    return 64;
                }
            } else {
                fprintf(stderr, "Unknown option: %s\n", option.UTF8String);
                return 64;
            }
        }
        NSError *error = nil;
        if (![NSFileManager.defaultManager createDirectoryAtPath:output withIntermediateDirectories:YES attributes:nil error:&error]) {
            fprintf(stderr, "Cannot create output directory: %s\n", error.description.UTF8String);
            return 74;
        }
        NSString *path = [output stringByAppendingPathComponent:[NSString stringWithFormat:@"virtual-display-%@.jsonl", NSUUID.UUID.UUIDString]];
        int descriptor = open(path.fileSystemRepresentation, O_WRONLY | O_CREAT | O_EXCL, 0600);
        if (descriptor < 0) { perror("Cannot create event log"); return 74; }
        LogFD = descriptor;
        struct sigaction deadlineAction = {0};
        deadlineAction.sa_handler = HardDeadline;
        sigemptyset(&deadlineAction.sa_mask);
        if (sigaction(SIGALRM, &deadlineAction, NULL) != 0) { perror("Cannot install hard deadline"); return 74; }
        unsigned int hardDeadlineSeconds = (unsigned int)ceil(duration + 10);
        alarm(hardDeadlineSeconds);
        LogFile = [[NSFileHandle alloc] initWithFileDescriptor:descriptor closeOnDealloc:YES];
        LogLock = [[NSLock alloc] init];
        Record(@"start", @{@"log_path": path, @"bundle_id": NSBundle.mainBundle.bundleIdentifier ?: @"",
                          @"private_api": @YES, @"requested_width": @1280, @"requested_height": @720, @"requested_scale": @1,
                          @"requested_stop_after_seconds": @(duration), @"hard_deadline_after_seconds": @(hardDeadlineSeconds)});
        NSApplication *app = NSApplication.sharedApplication;
        [app setActivationPolicy:NSApplicationActivationPolicyRegular];
        VirtualDisplayProbe *probe = [[VirtualDisplayProbe alloc] init];
        probe.duration = duration;
        probe.inspectOnly = inspectOnly;
        app.delegate = probe;
        [app run];
        // Keep the delegate alive through the application run loop under ARC.
        [probe requestStop:@"runloop_returned" code:1];
        return 1;
    }
}
