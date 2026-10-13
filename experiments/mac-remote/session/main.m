#import <AppKit/AppKit.h>
#import <ApplicationServices/ApplicationServices.h>
#import <Security/Security.h>
#import <IOKit/IOKitLib.h>
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <mach/mach_time.h>
#include <signal.h>
#include <unistd.h>

static int LogFD = -1;
static uint64_t StartTicks;
static mach_timebase_info_data_t Timebase;
static BOOL SwitchRequested;
static BOOL SawInactive;
static BOOL SawReturn;
static SecuritySessionId InitialSession;
static BOOL HaveInitialSession;
static NSMutableArray *ObserverTokens;
static dispatch_source_t DeadlineTimer;

static double MonotonicSeconds(void) {
    return (double)mach_absolute_time() * Timebase.numer / Timebase.denom / 1e9;
}

static void HardDeadline(int signalNumber) {
    (void)signalNumber;
    // Only async-signal-safe operations: this also bounds a stuck private call.
    static const char record[] = "{\"event\":\"hard_deadline\",\"max_runtime_seconds\":120,\"exit_code\":124}\n";
    if (LogFD >= 0) write(LogFD, record, sizeof(record) - 1);
    _exit(124);
}

static void Emit(NSString *event, NSDictionary *fields) {
    NSMutableDictionary *record = [fields mutableCopy];
    record[@"event"] = event;
    record[@"monotonic_seconds"] = @(MonotonicSeconds());
    record[@"elapsed_seconds"] = @((double)(mach_absolute_time() - StartTicks) * Timebase.numer / Timebase.denom / 1e9);
    record[@"pid"] = @(getpid());
    NSError *error = nil;
    NSData *data = [NSJSONSerialization dataWithJSONObject:record options:NSJSONWritingSortedKeys error:&error];
    if (!data) {
        fprintf(stderr, "Cannot serialize observer record: %s\n", error.localizedDescription.UTF8String);
        exit(74);
    }
    NSMutableData *line = [data mutableCopy];
    [line appendBytes:"\n" length:1];
    const uint8_t *bytes = line.bytes;
    NSUInteger remaining = line.length;
    while (remaining) {
        ssize_t count = write(LogFD, bytes, remaining);
        if (count < 0 && errno == EINTR) continue;
        if (count <= 0) { perror("write log"); exit(74); }
        bytes += count;
        remaining -= (NSUInteger)count;
    }
}

static NSDictionary *DisplaySnapshot(void) {
    CGDirectDisplayID identifiers[64];
    uint32_t count = 0;
    CGError error = CGGetOnlineDisplayList(64, identifiers, &count);
    NSMutableArray *displays = [NSMutableArray array];
    if (error == kCGErrorSuccess) {
        for (uint32_t i = 0; i < count; ++i) {
            CGDirectDisplayID identifier = identifiers[i];
            CGRect bounds = CGDisplayBounds(identifier);
            [displays addObject:@{
                @"id": @(identifier), @"online": @(CGDisplayIsOnline(identifier)),
                @"active": @(CGDisplayIsActive(identifier)), @"asleep": @(CGDisplayIsAsleep(identifier)),
                @"main": @(CGDisplayIsMain(identifier)), @"built_in": @(CGDisplayIsBuiltin(identifier)),
                @"pixel_width": @(CGDisplayPixelsWide(identifier)), @"pixel_height": @(CGDisplayPixelsHigh(identifier)),
                @"bounds": @[@(bounds.origin.x), @(bounds.origin.y), @(bounds.size.width), @(bounds.size.height)]
            }];
        }
    }
    return @{@"cg_error": @(error), @"online_displays": displays, @"capacity": @64,
             @"possibly_truncated": @(count == 64)};
}

static NSDictionary *SessionSnapshot(void) {
    SecuritySessionId session = 0;
    SessionAttributeBits attributes = 0;
    OSStatus status = SessionGetInfo(callerSecuritySession, &session, &attributes);
    NSMutableDictionary *result = [@{@"session_get_info_status": @(status),
        @"process_uid": @(getuid()), @"process_euid": @(geteuid())} mutableCopy];
    if (status == errSecSuccess) {
        result[@"security_session_id"] = @(session);
        result[@"security_session_attributes_raw"] = @(attributes);
        if (!HaveInitialSession) { InitialSession = session; HaveInitialSession = YES; }
        result[@"same_security_session_as_start"] = @(session == InitialSession);
    }

    NSDictionary *cg = CFBridgingRelease(CGSessionCopyCurrentDictionary());
    result[@"cg_dictionary_available"] = @(cg != nil);
    // Whitelist only known scalar values; no usernames, UUIDs, or other users' sessions.
    NSDictionary *keys = @{
        @"user_uid": (__bridge NSString *)kCGSessionUserIDKey,
        @"on_console": (__bridge NSString *)kCGSessionOnConsoleKey,
        @"login_done": (__bridge NSString *)kCGSessionLoginDoneKey,
        @"screen_locked_private_hint": @"kCGSSessionScreenIsLocked"
    };
    for (NSString *outputKey in keys) {
        id value = cg[keys[outputKey]];
        if ([value isKindOfClass:NSNumber.class]) result[outputKey] = value;
    }

    io_registry_entry_t root = IORegistryGetRootEntry(kIOMainPortDefault);
    result[@"ioreg_root_available"] = @(root != MACH_PORT_NULL);
    if (root != MACH_PORT_NULL) {
        id locked = CFBridgingRelease(IORegistryEntryCreateCFProperty(root, CFSTR("IOConsoleLocked"), kCFAllocatorDefault, 0));
        if ([locked isKindOfClass:NSNumber.class]) result[@"io_console_locked_undocumented_hint"] = locked;
        IOObjectRelease(root);
    }
    return result;
}

static void Snapshot(NSString *event, NSDictionary *extra) {
    NSMutableDictionary *fields = [extra mutableCopy];
    fields[@"session"] = SessionSnapshot();
    fields[@"displays"] = DisplaySnapshot();
    Emit(event, fields);
}

static void DisplayChanged(CGDirectDisplayID display, CGDisplayChangeSummaryFlags flags, void *context) {
    (void)context;
    double callbackTime = MonotonicSeconds();
    dispatch_async(dispatch_get_main_queue(), ^{
        Snapshot(@"display_reconfigured", @{@"display_id": @(display), @"flags_raw": @(flags),
                  @"callback_monotonic_seconds": @(callbackTime)});
    });
}

@interface SessionObserver : NSObject <NSApplicationDelegate>
@end

@implementation SessionObserver
- (void)lockHint:(NSNotification *)notification {
    // The notification names and IOConsoleLocked property have no public lock-state contract.
    Snapshot(@"screen_lock_distributed_hint", @{@"notification": notification.name});
}

- (void)applicationWillFinishLaunching:(NSNotification *)notification {
    (void)notification;
    ObserverTokens = [NSMutableArray array];
    NSNotificationCenter *workspace = NSWorkspace.sharedWorkspace.notificationCenter;
    [ObserverTokens addObject:[workspace addObserverForName:NSWorkspaceSessionDidResignActiveNotification
        object:nil queue:NSOperationQueue.mainQueue usingBlock:^(NSNotification *note) {
            SawInactive = YES;
            Snapshot(@"session_did_resign_active", @{@"notification": note.name});
        }]];
    [ObserverTokens addObject:[workspace addObserverForName:NSWorkspaceSessionDidBecomeActiveNotification
        object:nil queue:NSOperationQueue.mainQueue usingBlock:^(NSNotification *note) {
            Snapshot(@"session_did_become_active", @{@"notification": note.name});
            if (SawInactive && !SawReturn) {
                SawReturn = YES;
                Snapshot(@"session_return_observed", @{@"trigger": @"resign_then_become_active"});
            }
        }]];
    for (NSNotificationName name in @[NSWorkspaceScreensDidSleepNotification, NSWorkspaceScreensDidWakeNotification,
                                      NSWorkspaceWillSleepNotification, NSWorkspaceDidWakeNotification]) {
        [ObserverTokens addObject:[workspace addObserverForName:name object:nil queue:NSOperationQueue.mainQueue
            usingBlock:^(NSNotification *note) { Snapshot(@"workspace_power_notification", @{@"notification": note.name}); }]];
    }
    [ObserverTokens addObject:[NSNotificationCenter.defaultCenter addObserverForName:NSApplicationDidChangeScreenParametersNotification
        object:nil queue:NSOperationQueue.mainQueue usingBlock:^(NSNotification *note) {
            Snapshot(@"screen_parameters_changed", @{@"notification": note.name});
        }]];
    NSDistributedNotificationCenter *distributed = NSDistributedNotificationCenter.defaultCenter;
    for (NSString *name in @[@"com.apple.screenIsLocked", @"com.apple.screenIsUnlocked"]) {
        [distributed addObserver:self selector:@selector(lockHint:) name:name object:nil
            suspensionBehavior:NSNotificationSuspensionBehaviorDeliverImmediately];
    }
    CGError callbackStatus = CGDisplayRegisterReconfigurationCallback(DisplayChanged, NULL);
    Snapshot(@"observer_ready", @{@"max_runtime_seconds": @120, @"normal_stop_seconds": @119,
        @"switch_requested": @(SwitchRequested), @"switch_grace_seconds": @3,
        @"display_callback_registration_status": @(callbackStatus),
        @"bundle_identifier": NSBundle.mainBundle.bundleIdentifier ?: @"unbundled",
        @"operating_system": NSProcessInfo.processInfo.operatingSystemVersionString});

    // Undocumented lock hints have no delivery guarantee. A bounded 1 Hz sample
    // corroborates their state and proves the observer is still making progress.
    [NSTimer scheduledTimerWithTimeInterval:1.0 repeats:YES block:^(NSTimer *timer) {
        (void)timer;
        Snapshot(@"periodic_sample", @{});
    }];

    if (SwitchRequested) {
        dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 3 * NSEC_PER_SEC), dispatch_get_main_queue(), ^{
            NSDictionary *session = SessionSnapshot();
            if (![session[@"on_console"] boolValue] || ![session[@"login_done"] boolValue]) {
                Snapshot(@"switch_skipped", @{@"reason": @"requires_on_console_and_login_done"});
                return;
            }
            const char *path = "/System/Library/PrivateFrameworks/login.framework/Versions/A/login";
            void *library = dlopen(path, RTLD_LAZY | RTLD_LOCAL);
            if (!library) {
                const char *error = dlerror();
                Emit(@"switch_unavailable", @{@"stage": @"dlopen", @"error": error ? @(error) : @"unknown"});
                return;
            }
            dlerror();
            OSStatus (*switchFunction)(void) = (OSStatus (*)(void))dlsym(library, "SACSwitchToLoginWindow");
            const char *error = dlerror();
            if (error || !switchFunction) {
                Emit(@"switch_unavailable", @{@"stage": @"dlsym", @"error": error ? @(error) : @"symbol missing"});
                return;
            }
            Snapshot(@"switch_call_begin", @{@"api": @"SACSwitchToLoginWindow", @"private_api": @YES});
            OSStatus result = switchFunction();
            Snapshot(@"switch_call_return", @{@"os_status": @(result), @"private_api": @YES});
            // Keep the dynamically loaded framework resident until the process exits.
        });
    }

    // dispatch_after adds implicit leeway. Use one explicit strict timer for
    // this deadline; even zero leeway cannot guarantee prompt queue execution.
    double target = (double)StartTicks * Timebase.numer / Timebase.denom / 1e9 + 119.0;
    double scheduledAt = MonotonicSeconds();
    dispatch_time_t deadline = dispatch_time(DISPATCH_TIME_NOW,
        (int64_t)(MAX(0.0, target - scheduledAt) * NSEC_PER_SEC));
    DeadlineTimer = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0,
        DISPATCH_TIMER_STRICT, dispatch_get_main_queue());
    dispatch_source_set_timer(DeadlineTimer, deadline, DISPATCH_TIME_FOREVER, 0);
    dispatch_source_set_event_handler(DeadlineTimer, ^{
        double firedAt = MonotonicSeconds();
        Emit(@"timer_fired", @{@"timer": @"normal_stop", @"target_monotonic_seconds": @(target),
             @"callback_monotonic_seconds": @(firedAt), @"lateness_seconds": @(firedAt - target)});
        dispatch_source_cancel(DeadlineTimer);
        Snapshot(@"observer_stopped", @{@"reason": @"deadline", @"saw_session_inactive": @(SawInactive),
                 @"saw_session_return": @(SawReturn)});
        CGDisplayRemoveReconfigurationCallback(DisplayChanged, NULL);
        [NSDistributedNotificationCenter.defaultCenter removeObserver:self];
        exit(0);
    });
    Emit(@"deadline_scheduled", @{@"timer": @"normal_stop", @"mechanism": @"dispatch_source_timer",
         @"strict": @YES, @"leeway_nanoseconds": @0, @"target_monotonic_seconds": @(target),
         @"scheduled_monotonic_seconds": @(scheduledAt), @"target_elapsed_seconds": @119});
    dispatch_activate(DeadlineTimer);
}
@end

int main(int argc, const char *argv[]) {
    @autoreleasepool {
        mach_timebase_info(&Timebase);
        StartTicks = mach_absolute_time();
        NSString *logPath = nil;
        for (int i = 1; i < argc; ++i) {
            NSString *argument = @(argv[i]);
            if ([argument isEqualToString:@"--log"] && i + 1 < argc) logPath = @(argv[++i]);
            else if ([argument isEqualToString:@"--switch-to-login-window"]) SwitchRequested = YES;
            else {
                fprintf(stderr, "Usage: MacSessionObserver --log ABSOLUTE_NEW_JSONL [--switch-to-login-window]\n");
                return [argument isEqualToString:@"--help"] ? 0 : 64;
            }
        }
        if (!logPath.isAbsolutePath) { fprintf(stderr, "--log requires an absolute new file path\n"); return 64; }
        LogFD = open(logPath.fileSystemRepresentation, O_WRONLY | O_CREAT | O_EXCL | O_CLOEXEC, 0600);
        if (LogFD < 0) { perror("open log"); return 73; }
        signal(SIGALRM, HardDeadline);
        double hardScheduledAt = MonotonicSeconds();
        alarm(120);
        Emit(@"observer_start", @{@"switch_requested": @(SwitchRequested), @"max_runtime_seconds": @120});
        Emit(@"deadline_scheduled", @{@"timer": @"hard_stop", @"mechanism": @"SIGALRM",
             @"scheduled_monotonic_seconds": @(hardScheduledAt),
             @"target_monotonic_seconds": @(hardScheduledAt + 120.0), @"delay_seconds": @120});
        NSApplication *application = NSApplication.sharedApplication;
        [application setActivationPolicy:NSApplicationActivationPolicyAccessory];
        __attribute__((objc_precise_lifetime)) SessionObserver *delegate = [SessionObserver new];
        application.delegate = delegate;
        [application run];
        return 0;
    }
}
