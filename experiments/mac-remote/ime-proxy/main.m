#import <Cocoa/Cocoa.h>
#import <Carbon/Carbon.h>
#import <InputMethodKit/InputMethodKit.h>
#import <sys/socket.h>
#import <sys/un.h>
#import <sys/stat.h>
#import <fcntl.h>
#import <unistd.h>
#import <math.h>

// Isolated IMK experiment. All controller, IPC and composition state is confined
// to the AppKit main queue. There is no network listener or document polling.
@class AnyRemoteInputController, Peer;
static AnyRemoteInputController *activeController;
static AnyRemoteInputController *compositionController;
static id<IMKTextInput> compositionClient;
static Peer *peer;
static uint64_t contextGeneration = 1, nextSequence;
static NSString *compositionID, *ownedText;
static NSRange ownedRange, initialSelection;
static BOOL cleanupPending;
static BOOL mutationInProgress, cancellationInProgress;
static uint64_t compositionSerial;
static NSString *deferredCancelReason;
static NSFileHandle *logFile;

static void Log(NSString *event, NSDictionary *data) {
    NSMutableDictionary *record = [data mutableCopy] ?: [NSMutableDictionary new];
    record[@"event"] = event;
    record[@"pid"] = @(getpid());
    record[@"uptime"] = @(NSProcessInfo.processInfo.systemUptime);
    NSData *json = [NSJSONSerialization dataWithJSONObject:record options:0 error:nil];
    if (json) { [logFile writeData:json]; [logFile writeData:[@"\n" dataUsingEncoding:NSUTF8StringEncoding]]; }
}

static NSArray *RangeJSON(NSRange range) {
    if (range.location == NSNotFound || range.length == NSNotFound) return nil;
    return @[@(range.location), @(range.length)];
}

static BOOL ConsoleActive(void) {
    NSDictionary *state = CFBridgingRelease(CGSessionCopyCurrentDictionary());
    return [state[(__bridge NSString *)kCGSessionOnConsoleKey] boolValue] &&
           [state[(__bridge NSString *)kCGSessionLoginDoneKey] boolValue];
}

static BOOL Allowed(NSString *bundle) {
    return [@[@"com.apple.TextEdit", @"com.apple.Safari", @"dev.anyremote.research.MacFixture"] containsObject:bundle ?: @""];
}

@interface AnyRemoteInputController : IMKInputController
@property(nonatomic) BOOL activated;
@property(nonatomic) pid_t activationPID;
@end

static NSDictionary *Snapshot(void);
static void EmitContext(void);
static BOOL CancelComposition(NSString *reason);
static NSDictionary *Request(NSDictionary *request);

@interface Peer : NSObject
@property(nonatomic) int fd;
@property(nonatomic) BOOL closed;
@property(nonatomic) BOOL writing;
@property(nonatomic) dispatch_source_t reader;
@property(nonatomic) dispatch_source_t writer;
@property(nonatomic) NSMutableData *input;
@property(nonatomic) NSMutableData *output;
@property(nonatomic) NSUInteger queuedMessages;
- (instancetype)initWithFD:(int)fd;
- (void)send:(NSDictionary *)message;
- (void)close;
@end

static void Emit(NSDictionary *message) { [peer send:message]; }

@implementation Peer
- (instancetype)initWithFD:(int)fd {
    if ((self = [super init])) {
        self.fd = fd; self.input = [NSMutableData new]; self.output = [NSMutableData new];
        fcntl(fd, F_SETFL, O_NONBLOCK);
        int noSigPipe = 1; setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &noSigPipe, sizeof(noSigPipe));
        self.reader = dispatch_source_create(DISPATCH_SOURCE_TYPE_READ, fd, 0, dispatch_get_main_queue());
        self.writer = dispatch_source_create(DISPATCH_SOURCE_TYPE_WRITE, fd, 0, dispatch_get_main_queue());
        __weak Peer *weakSelf = self;
        dispatch_source_set_event_handler(self.reader, ^{ [weakSelf readReady]; });
        dispatch_source_set_event_handler(self.writer, ^{ [weakSelf writeReady]; });
        __block unsigned cancellations = 0;
        dispatch_block_t finishFD = ^{ if (++cancellations == 2) close(fd); };
        dispatch_source_set_cancel_handler(self.reader, finishFD);
        dispatch_source_set_cancel_handler(self.writer, finishFD);
        dispatch_resume(self.reader);
    }
    return self;
}
- (void)readReady {
    if (self.closed) return;
    uint8_t buffer[8192]; ssize_t count = recv(self.fd, buffer, sizeof(buffer), 0);
    if (count <= 0) { if (count == 0 || (errno != EAGAIN && errno != EINTR)) [self close]; return; }
    [self.input appendBytes:buffer length:(NSUInteger)count];
    if (self.input.length > 65536) { [self close]; return; }
    while (!self.closed) {
        const uint8_t *bytes = self.input.bytes;
        const uint8_t *end = memchr(bytes, '\n', self.input.length);
        if (!end) break;
        NSUInteger length = (NSUInteger)(end - bytes);
        NSData *line = [self.input subdataWithRange:NSMakeRange(0, length)];
        [self.input replaceBytesInRange:NSMakeRange(0, length + 1) withBytes:NULL length:0];
        id request = [NSJSONSerialization JSONObjectWithData:line options:0 error:nil];
        if (![request isKindOfClass:NSDictionary.class]) { [self close]; return; }
        @try {
            NSDictionary *result = Request(request);
            if (request[@"id"]) [self send:@{@"id":request[@"id"], @"ok":@YES, @"result":result ?: @{}}];
        } @catch (NSException *exception) {
            Log(@"ime_request_failed", @{@"op":request[@"op"] ?: @"", @"error":exception.reason ?: @"exception"});
            if (request[@"id"]) [self send:@{@"id":request[@"id"], @"ok":@NO, @"error":exception.reason ?: @"IMK exception"}];
            else [self close];
        }
    }
}
- (void)send:(NSDictionary *)message {
    if (self.closed) return;
    NSData *data = [NSJSONSerialization dataWithJSONObject:message options:0 error:nil];
    if (!data || data.length > 65536 || self.output.length + data.length > 262144 || self.queuedMessages >= 64) {
        [self close]; return;
    }
    [self.output appendData:data]; [self.output appendBytes:"\n" length:1]; self.queuedMessages++;
    if (!self.writing) { self.writing = YES; dispatch_resume(self.writer); }
}
- (void)writeReady {
    if (self.closed) return;
    ssize_t count = send(self.fd, self.output.bytes, self.output.length, 0);
    if (count < 0) { if (errno != EAGAIN && errno != EINTR) [self close]; return; }
    [self.output replaceBytesInRange:NSMakeRange(0, (NSUInteger)count) withBytes:NULL length:0];
    if (!self.output.length) { self.queuedMessages = 0; self.writing = NO; dispatch_suspend(self.writer); }
}
- (void)close {
    if (self.closed) return;
    self.closed = YES;
    dispatch_source_cancel(self.reader);
    if (!self.writing) dispatch_resume(self.writer);
    dispatch_source_cancel(self.writer);
    shutdown(self.fd, SHUT_RDWR);
    if (peer == self) {
        peer = nil;
        BOOL cleaned = CancelComposition(@"transport_disconnected");
        contextGeneration++;
        Log(@"ime_transport_closed", @{@"cleanup_ok":@(cleaned), @"context_generation":@(contextGeneration)});
    }
}
@end

static void Require(BOOL condition, NSString *message) {
    if (!condition) @throw [NSException exceptionWithName:@"InputLab" reason:message userInfo:nil];
}

static uint64_t Integer(NSDictionary *r, NSString *key, uint64_t maximum) {
    id value = r[key];
    Require([value isKindOfClass:NSNumber.class] && CFGetTypeID((__bridge CFTypeRef)value) != CFBooleanGetTypeID(), [key stringByAppendingString:@" must be an integer"]);
    double number = [value doubleValue];
    Require(isfinite(number) && number >= 0 && floor(number) == number && number <= maximum, [key stringByAppendingString:@" out of range"]);
    return [value unsignedLongLongValue];
}

static NSString *Text(NSDictionary *request) {
    id text = request[@"text"];
    Require([text isKindOfClass:NSString.class] && [text length] <= 4096, @"text must be at most 4096 UTF-16 units");
    return text;
}

static BOOL Boundary(NSString *text, NSUInteger at) {
    if (at == 0 || at == text.length) return YES;
    unichar left = [text characterAtIndex:at - 1], right = [text characterAtIndex:at];
    return !(CFStringIsSurrogateHighCharacter(left) && CFStringIsSurrogateLowCharacter(right));
}

static BOOL ContextMatches(AnyRemoteInputController *controller, id<IMKTextInput> client, uint64_t generation) {
    if (!controller || !client || activeController != controller || controller.client != client ||
        !controller.activated || contextGeneration != generation || !ConsoleActive()) return NO;
    NSRunningApplication *front = NSWorkspace.sharedWorkspace.frontmostApplication;
    return front.processIdentifier == controller.activationPID && Allowed(front.bundleIdentifier);
}

static BOOL SameComposition(AnyRemoteInputController *controller, id<IMKTextInput> client,
                            NSString *identifier, uint64_t serial) {
    return identifier && compositionID == identifier && compositionSerial == serial &&
        compositionController == controller && compositionClient == client;
}

static NSDictionary *Snapshot(void) {
    NSMutableDictionary *s = [@{@"context_generation":@(contextGeneration), @"available":@NO,
        @"cleanup_pending":@(cleanupPending), @"composition_id":compositionID ?: NSNull.null,
        @"next_sequence":@(nextSequence), @"coordinate_space":@"quartz_global_points_top_left",
        @"candidate_anchor_rect":NSNull.null, @"selected_range":NSNull.null, @"marked_range":NSNull.null} mutableCopy];
    // Lifecycle callbacks can reenter while a client IPC is outstanding. Do not
    // start more IPC from their notifications; the outer mutation emits a fresh
    // context after its guard is released.
    if (mutationInProgress) return s;
    AnyRemoteInputController *controller = activeController;
    id<IMKTextInput> client = controller.client;
    uint64_t generation = contextGeneration, serial = compositionSerial;
    void (^check)(void) = ^{
        Require(!mutationInProgress && !cleanupPending && compositionSerial == serial &&
                ContextMatches(controller, client, generation), @"IMK context changed during snapshot");
    };
    @try {
        if (!cleanupPending && ContextMatches(controller, client, generation)) {
            NSString *bundle = [client bundleIdentifier]; check();
            Require([bundle isEqualToString:NSWorkspace.sharedWorkspace.frontmostApplication.bundleIdentifier], @"IMK client bundle differs from foreground app");
            s[@"bundle_id"] = bundle ?: @"";
            s[@"pid"] = @(controller.activationPID);
            s[@"available"] = @YES;
            NSRange selected = [client selectedRange]; check();
            NSRange marked = [client markedRange]; check();
            s[@"selected_range"] = RangeJSON(selected) ?: NSNull.null;
            s[@"marked_range"] = RangeJSON(marked) ?: NSNull.null;
            NSRect rect = NSZeroRect;
            // IMK's index is a character index, not an insertion position: n is
            // invalid for n marked UTF-16 units. Use the composition-start
            // anchor (or insertion point when unmarked), as native IMEs do.
            // Do not estimate glyph widths or mislabel this as the end caret.
            [client attributesForCharacterIndex:0 lineHeightRectangle:&rect];
            check();
            // IMK returns AppKit screen coordinates. Main display top is the
            // origin of Quartz global coordinates; do not use the focused screen.
            CGFloat top = NSMaxY(NSScreen.screens.firstObject.frame);
            if (isfinite(rect.origin.x) && isfinite(rect.origin.y) && rect.size.height > 0 && rect.size.height < 1000 && rect.size.width >= 0 && rect.size.width < 1000) {
                s[@"candidate_anchor_rect"] = @[@(rect.origin.x), @(top - NSMaxY(rect)), @(MAX(1, rect.size.width)), @(rect.size.height)];
                s[@"candidate_anchor_kind"] = ownedText.length ? @"composition_start" : @"insertion_point";
            }
        }
    } @catch (NSException *exception) {
        s[@"context_generation"] = @(contextGeneration);
        s[@"cleanup_pending"] = @(cleanupPending);
        s[@"composition_id"] = compositionID ?: NSNull.null;
        s[@"next_sequence"] = @(nextSequence);
        s[@"available"] = @NO; s[@"snapshot_error"] = exception.name;
        s[@"selected_range"] = NSNull.null; s[@"marked_range"] = NSNull.null;
        s[@"candidate_anchor_rect"] = NSNull.null;
        [s removeObjectForKey:@"candidate_anchor_kind"];
    }
    return s;
}

static void EmitContext(void) {
    NSMutableDictionary *message = [Snapshot() mutableCopy]; message[@"event"] = @"ime_context"; Emit(message);
}

static BOOL ClearComposition(AnyRemoteInputController *controller, id<IMKTextInput> client,
                             NSString *identifier, uint64_t serial) {
    if (!SameComposition(controller, client, identifier, serial)) return NO;
    compositionID = nil; ownedText = nil; compositionController = nil; compositionClient = nil;
    nextSequence = 0; cleanupPending = NO;
    ownedRange = NSMakeRange(NSNotFound, 0);
    compositionSerial++;
    return YES;
}

static BOOL VerifyOwned(id<IMKTextInput> client, NSString *text, NSRange range,
                        NSRange selection, void (^check)(void)) {
    if (!text.length) {
        NSRange selected = [client selectedRange]; check();
        NSRange marked = [client markedRange]; check();
        return NSEqualRanges(selected, selection) && (marked.location == NSNotFound || marked.length == 0);
    }
    NSRange actual = [client markedRange]; check();
    if (!NSEqualRanges(actual, range) || actual.location == NSNotFound || actual.length != text.length) {
        Log(@"ime_verify_range_failed", @{@"expected":RangeJSON(range) ?: NSNull.null, @"actual":RangeJSON(actual) ?: NSNull.null});
        return NO;
    }
    NSString *actualText = [[client attributedSubstringFromRange:actual] string]; check();
    if (![actualText isEqualToString:text]) Log(@"ime_verify_text_failed", @{@"nil":@(actualText == nil), @"length":@(actualText.length), @"expected_length":@(text.length)});
    return [actualText isEqualToString:text];
}

// Caller holds mutationInProgress. Cancellation may address an inactive old
// controller, but every IPC must still belong to this exact composition.
static BOOL CancelOwnedComposition(NSString *reason) {
    AnyRemoteInputController *controller = compositionController;
    id<IMKTextInput> client = compositionClient;
    NSString *oldID = compositionID;
    NSString *text = ownedText;
    NSRange range = ownedRange, selection = initialSelection;
    uint64_t serial = compositionSerial, generation = contextGeneration;
    void (^check)(void) = ^{
        Require(SameComposition(controller, client, oldID, serial) && contextGeneration == generation,
                @"IMK composition changed during cancellation");
    };
    BOOL success = NO;
    cancellationInProgress = YES;
    @try {
        check();
        if (!text.length) {
            NSRange marked = [client markedRange]; check();
            success = marked.location == NSNotFound || marked.length == 0;
        }
        else if (VerifyOwned(client, text, range, selection, check)) {
            [client setMarkedText:@"" selectionRange:NSMakeRange(0, 0) replacementRange:NSMakeRange(NSNotFound, NSNotFound)];
            check();
            NSRange marked = [client markedRange]; check();
            success = marked.location == NSNotFound || marked.length == 0;
        }
        if (success) success = ClearComposition(controller, client, oldID, serial);
    } @catch (NSException *exception) { Log(@"ime_cleanup_exception", @{@"name":exception.name}); }
    @finally { cancellationInProgress = NO; }
    if (!success && SameComposition(controller, client, oldID, serial)) cleanupPending = YES;
    Log(@"ime_cancelled", @{@"reason":reason, @"composition_id":oldID, @"cleanup_ok":@(success)});
    return success;
}

static BOOL CancelComposition(NSString *reason) {
    if (!compositionID) return !cleanupPending;
    if (mutationInProgress) {
        cleanupPending = YES;
        // A cancellation callback caused by cancellation itself must not recurse
        // or schedule an unbounded retry. It remains pending for explicit retry.
        if (!cancellationInProgress && !deferredCancelReason) deferredCancelReason = [reason copy];
        return NO;
    }
    mutationInProgress = YES;
    @try { return CancelOwnedComposition(reason); }
    @finally { mutationInProgress = NO; }
}

static NSDictionary *Request(NSDictionary *r) {
    NSString *op = r[@"op"];
    Require([op isKindOfClass:NSString.class], @"missing op");
    if ([op isEqualToString:@"ime_status"]) return Snapshot();
    if ([op isEqualToString:@"ime_cancel_all"]) {
        BOOL cleaned = CancelComposition(r[@"reason"] ?: @"host_cancel_all");
        contextGeneration++;
        Emit(@{@"event":@"ime_cancelled_all", @"cancel_token":r[@"cancel_token"] ?: NSNull.null,
               @"context_generation":@(contextGeneration), @"cleanup_ok":@(cleaned)});
        EmitContext(); return Snapshot();
    }
    Require(!mutationInProgress, @"Another IMK mutation is in progress");
    AnyRemoteInputController *controller = activeController;
    id<IMKTextInput> client = controller.client;
    uint64_t generation = contextGeneration, serial = compositionSerial;
    NSString *oldID = compositionID;
    AnyRemoteInputController *oldOwner = compositionController;
    id<IMKTextInput> oldClient = compositionClient;
    NSString *previousText = ownedText;
    NSRange previousRange = ownedRange, previousSelection = initialSelection;
    Require(Integer(r, @"context_generation", UINT32_MAX) == generation, @"Stale IMK context generation");
    Require(Integer(r, @"target_pid", INT32_MAX) == (uint64_t)controller.activationPID, @"Target PID differs from active IMK client");
    Require(Integer(r, @"epoch", UINT32_MAX) > 0, @"Missing host control epoch");
    NSString *identifier = r[@"composition_id"];
    Require([identifier isKindOfClass:NSString.class] && identifier.length > 0 && identifier.length <= 64, @"Invalid composition ID");
    void (^check)(void) = ^{
        Require(!cleanupPending && ContextMatches(controller, client, generation) &&
                compositionSerial == serial && compositionID == oldID &&
                compositionController == oldOwner && compositionClient == oldClient,
                @"IMK context or composition changed during client IPC");
    };
    BOOL writeAttempted = NO;
    mutationInProgress = YES;
    @try {
        check();
        NSString *bundle = [client bundleIdentifier]; check();
        Require([bundle isEqualToString:NSWorkspace.sharedWorkspace.frontmostApplication.bundleIdentifier], @"IMK client bundle differs from foreground app");
        if ([op isEqualToString:@"ime_begin"]) {
            Require(!oldID, @"A composition already exists");
            NSRange selected = [client selectedRange]; check();
            NSRange marked = [client markedRange]; check();
            Require(selected.location != NSNotFound && selected.length == 0, @"Experiment requires a known collapsed selection");
            Require(marked.location == NSNotFound || marked.length == 0, @"Client already has marked text");
            compositionController = controller; compositionClient = client; compositionID = identifier;
            initialSelection = selected; ownedText = @""; ownedRange = NSMakeRange(NSNotFound, 0); nextSequence = 1;
            compositionSerial++;
            Log(@"ime_begin", @{@"composition_id":identifier, @"context_generation":@(generation), @"target_pid":@(controller.activationPID)});
        } else {
            Require([oldID isEqualToString:identifier] && SameComposition(controller, client, oldID, serial), @"Composition is not owned by this context");
            Require(Integer(r, @"sequence", UINT32_MAX) == nextSequence, @"Wrong composition sequence");
            Require(VerifyOwned(client, previousText, previousRange, previousSelection, check), @"Client marked text or insertion point changed; refusing to overwrite");
            if ([op isEqualToString:@"ime_cancel"]) {
                Require(CancelOwnedComposition(@"client_cancel"), @"Cancellation cleanup incomplete");
            } else if ([op isEqualToString:@"ime_update"]) {
                NSString *text = Text(r);
                NSUInteger start = Integer(r, @"selection_start", text.length), length = Integer(r, @"selection_length", text.length);
                Require(length <= text.length - start && Boundary(text, start) && Boundary(text, start + length), @"Invalid UTF-16 selection");
                NSUInteger expectedLocation = previousText.length ? previousRange.location : previousSelection.location;
                // NSString takes IMK's default highlighting path, which selected
                // the entire marked string in our TextEdit/WebKit tests.
                id markedText = [[NSAttributedString alloc] initWithString:text];
                writeAttempted = YES;
                [client setMarkedText:markedText selectionRange:NSMakeRange(start, length) replacementRange:NSMakeRange(NSNotFound, NSNotFound)];
                check();
                NSRange updatedRange = [client markedRange]; check();
                if (text.length) {
                    Require(updatedRange.location == expectedLocation && updatedRange.length == text.length,
                            @"Client marked range moved or changed length");
                    NSString *actualText = [[client attributedSubstringFromRange:updatedRange] string]; check();
                    Require([actualText isEqualToString:text], @"Client did not retain the expected native marked text");
                } else {
                    Require(updatedRange.location == NSNotFound || updatedRange.length == 0, @"Client retained marked text after empty update");
                    NSRange selected = [client selectedRange]; check();
                    Require(NSEqualRanges(selected, NSMakeRange(expectedLocation, 0)), @"Insertion point moved after empty update");
                    initialSelection = selected;
                }
                ownedRange = updatedRange; ownedText = text;
                nextSequence++;
                Log(@"ime_update", @{@"composition_id":identifier, @"utf16_length":@(text.length), @"marked_range":RangeJSON(updatedRange) ?: NSNull.null});
            } else if ([op isEqualToString:@"ime_commit"]) {
                NSString *text = Text(r);
                writeAttempted = YES;
                [client insertText:text replacementRange:NSMakeRange(NSNotFound, NSNotFound)];
                check();
                Require(ClearComposition(controller, client, oldID, serial), @"Composition changed before commit cleanup");
                Log(@"ime_commit", @{@"composition_id":identifier, @"utf16_length":@(text.length)});
            } else Require(NO, @"Unknown IME operation");
        }
    } @catch (NSException *exception) {
        if (writeAttempted && SameComposition(controller, client, oldID, serial)) cleanupPending = YES;
        @throw;
    } @finally {
        mutationInProgress = NO;
        NSString *reason = deferredCancelReason; deferredCancelReason = nil;
        if (reason) CancelComposition(reason); // One attempt; cancellation never drains itself.
        EmitContext();
    }
    return Snapshot();
}

@implementation AnyRemoteInputController
- (NSUInteger)recognizedEvents:(id)sender {
    // The default key-down-only mask lets IMK end the marked session before
    // commitComposition: on an outside click. Cancel while it is still owned,
    // then return NO from handleEvent so normal local mouse input continues.
    return NSEventMaskKeyDown | NSEventMaskLeftMouseDown | NSEventMaskRightMouseDown | NSEventMaskOtherMouseDown;
}
- (void)activateServer:(id)sender {
    if (activeController && activeController != self) CancelComposition(@"context_replaced");
    activeController = self; self.activated = YES;
    self.activationPID = NSWorkspace.sharedWorkspace.frontmostApplication.processIdentifier;
    contextGeneration++;
    Log(@"ime_activated", @{@"bundle_id":[self.client bundleIdentifier] ?: @"", @"target_pid":@(self.activationPID), @"context_generation":@(contextGeneration)});
    EmitContext();
}
- (void)deactivateServer:(id)sender {
    if (compositionController == self) CancelComposition(@"imk_deactivated");
    self.activated = NO;
    if (activeController == self) { activeController = nil; contextGeneration++; EmitContext(); }
    Log(@"ime_deactivated", @{});
}
- (BOOL)handleEvent:(NSEvent *)event client:(id)sender {
    if (compositionID && compositionController == self) { CancelComposition(@"local_key_or_mouse"); contextGeneration++; }
    EmitContext();
    return NO; // Ordinary local input remains the application's responsibility.
}
- (void)commitComposition:(id)sender {
    // A system focus change must not silently commit unconfirmed remote text.
    if (compositionController == self) {
        Log(@"ime_system_end", @{@"sender_matches":@(sender == compositionClient), @"client_matches":@(self.client == compositionClient)});
        CancelComposition(@"system_end_composition"); contextGeneration++; EmitContext();
    }
}
@end

int main(void) {
    @autoreleasepool {
        umask(0077);
        NSString *directory = [NSHomeDirectory() stringByAppendingPathComponent:@"Library/Application Support/AnyRemoteIME"];
        NSError *error;
        if (![NSFileManager.defaultManager createDirectoryAtPath:directory withIntermediateDirectories:YES attributes:@{NSFilePosixPermissions:@0700} error:&error]) return 1;
        NSString *path = [directory stringByAppendingPathComponent:@"lab.sock"];
        // Never unlink an existing endpoint blindly: another input method process
        // may own it. Recovery is an explicit lab operation after verifying exit.
        if ([NSFileManager.defaultManager fileExistsAtPath:path]) return 2;
        NSString *logPath = [directory stringByAppendingPathComponent:[NSString stringWithFormat:@"ime-%d.jsonl", getpid()]];
        if (![NSFileManager.defaultManager createFileAtPath:logPath contents:nil attributes:@{NSFilePosixPermissions:@0600}]) return 3;
        logFile = [NSFileHandle fileHandleForWritingAtPath:logPath];
        [NSApplication sharedApplication];
        IMKServer *server = [[IMKServer alloc] initWithName:NSBundle.mainBundle.infoDictionary[@"InputMethodConnectionName"] bundleIdentifier:NSBundle.mainBundle.bundleIdentifier];
        if (!server) return 4;
        int listener = socket(AF_UNIX, SOCK_STREAM, 0);
        struct sockaddr_un address = {0}; address.sun_family = AF_UNIX;
        if (strlen(path.fileSystemRepresentation) >= sizeof(address.sun_path)) return 5;
        strlcpy(address.sun_path, path.fileSystemRepresentation, sizeof(address.sun_path));
        if (bind(listener, (struct sockaddr *)&address, sizeof(address)) || chmod(path.fileSystemRepresentation, 0600) || listen(listener, 2)) return 6;
        fcntl(listener, F_SETFL, O_NONBLOCK);
        dispatch_source_t acceptor = dispatch_source_create(DISPATCH_SOURCE_TYPE_READ, listener, 0, dispatch_get_main_queue());
        dispatch_source_set_event_handler(acceptor, ^{
            int fd = accept(listener, NULL, NULL);
            if (fd < 0) return;
            uid_t uid; gid_t gid;
            if (getpeereid(fd, &uid, &gid) || uid != getuid() || peer) { close(fd); return; }
            peer = [[Peer alloc] initWithFD:fd];
            contextGeneration++;
            Log(@"ime_transport_connected", @{@"context_generation":@(contextGeneration)}); EmitContext();
        });
        dispatch_resume(acceptor);
        NSMutableArray *signalSources = [NSMutableArray new];
        for (NSNumber *number in @[@(SIGTERM), @(SIGINT)]) {
            int code = number.intValue; signal(code, SIG_IGN);
            dispatch_source_t source = dispatch_source_create(DISPATCH_SOURCE_TYPE_SIGNAL, code, 0, dispatch_get_main_queue());
            dispatch_source_set_event_handler(source, ^{
                BOOL cleaned = CancelComposition(@"process_exit"); [peer close];
                unlink(path.fileSystemRepresentation); Log(@"ime_exit", @{@"cleanup_ok":@(cleaned)});
                [logFile synchronizeFile]; [NSApp terminate:nil];
            });
            dispatch_resume(source); [signalSources addObject:source];
        }
        for (NSNotificationName name in @[NSWorkspaceSessionDidResignActiveNotification, NSWorkspaceWillSleepNotification]) {
            [NSWorkspace.sharedWorkspace.notificationCenter addObserverForName:name object:nil queue:NSOperationQueue.mainQueue usingBlock:^(NSNotification *note) {
                CancelComposition(@"session_unavailable"); contextGeneration++; EmitContext();
            }];
        }
        Log(@"ime_ready", @{@"socket":path, @"bundle_id":NSBundle.mainBundle.bundleIdentifier});
        [NSApp run];
        (void)server; (void)signalSources;
    }
    return 0;
}
