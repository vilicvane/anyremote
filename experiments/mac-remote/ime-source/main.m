#import <Foundation/Foundation.h>
#import <Carbon/Carbon.h>
#import <unistd.h>

// No keyboard events or document text are read by this metadata-only TIS tool.
static id Property(TISInputSourceRef source, CFStringRef key) {
    return source ? (__bridge id)TISGetInputSourceProperty(source, key) : nil;
}

static NSDictionary *SourceMetadata(TISInputSourceRef source) {
    NSMutableDictionary *result = [NSMutableDictionary dictionary];
    NSArray<NSArray *> *properties = @[
        @[@"source_id", (__bridge id)kTISPropertyInputSourceID],
        @[@"bundle_id", (__bridge id)kTISPropertyBundleID],
        @[@"name", (__bridge id)kTISPropertyLocalizedName],
        @[@"category", (__bridge id)kTISPropertyInputSourceCategory],
        @[@"type", (__bridge id)kTISPropertyInputSourceType],
        @[@"mode_id", (__bridge id)kTISPropertyInputModeID],
        @[@"languages", (__bridge id)kTISPropertyInputSourceLanguages],
        @[@"enabled", (__bridge id)kTISPropertyInputSourceIsEnabled],
        @[@"selected", (__bridge id)kTISPropertyInputSourceIsSelected],
        @[@"enable_capable", (__bridge id)kTISPropertyInputSourceIsEnableCapable],
        @[@"select_capable", (__bridge id)kTISPropertyInputSourceIsSelectCapable],
        @[@"ascii_capable", (__bridge id)kTISPropertyInputSourceIsASCIICapable]
    ];
    for (NSArray *entry in properties) {
        id value = Property(source, (__bridge CFStringRef)entry[1]);
        result[entry[0]] = value ?: NSNull.null;
    }
    return result;
}

static id CurrentMetadata(void) {
    TISInputSourceRef source = TISCopyCurrentKeyboardInputSource();
    if (!source) return NSNull.null;
    NSDictionary *result = SourceMetadata(source);
    CFRelease(source);
    return result;
}

static NSArray *AllMetadata(void) {
    CFArrayRef sources = TISCreateInputSourceList(NULL, true);
    if (!sources) return nil;
    NSMutableArray *result = [NSMutableArray arrayWithCapacity:(NSUInteger)CFArrayGetCount(sources)];
    for (CFIndex index = 0; index < CFArrayGetCount(sources); index++) {
        TISInputSourceRef source = (TISInputSourceRef)CFArrayGetValueAtIndex(sources, index);
        [result addObject:SourceMetadata(source)];
    }
    CFRelease(sources);
    [result sortUsingComparator:^NSComparisonResult(NSDictionary *left, NSDictionary *right) {
        NSString *a = [left[@"source_id"] isKindOfClass:NSString.class] ? left[@"source_id"] : @"";
        NSString *b = [right[@"source_id"] isKindOfClass:NSString.class] ? right[@"source_id"] : @"";
        return [a compare:b options:NSLiteralSearch];
    }];
    return result;
}

static int Output(NSDictionary *fields, int status) {
    NSMutableDictionary *result = [fields mutableCopy];
    result[@"pid"] = @(getpid());
    result[@"uid"] = @(getuid());
    result[@"uptime"] = @(NSProcessInfo.processInfo.systemUptime);
    NSError *error = nil;
    NSData *data = [NSJSONSerialization dataWithJSONObject:result options:NSJSONWritingSortedKeys error:&error];
    if (!data) {
        fprintf(stderr, "Cannot encode TIS metadata: %s\n", error.localizedDescription.UTF8String);
        return 1;
    }
    if (fwrite(data.bytes, 1, data.length, stdout) != data.length || fputc('\n', stdout) == EOF || fflush(stdout) != 0) {
        return 1;
    }
    return status;
}

static int Failure(NSString *command, NSString *message, int status) {
    return Output(@{@"command": command, @"ok": @NO, @"error": message}, status);
}

static TISInputSourceRef CopyExactSource(NSString *identifier, NSString **error) CF_RETURNS_RETAINED;
static TISInputSourceRef CopyExactSource(NSString *identifier, NSString **error) {
    NSDictionary *filter = @{(__bridge id)kTISPropertyInputSourceID: identifier};
    CFArrayRef matches = TISCreateInputSourceList((__bridge CFDictionaryRef)filter, true);
    if (!matches) {
        *error = @"TIS could not enumerate the requested source";
        return NULL;
    }
    CFIndex count = CFArrayGetCount(matches);
    TISInputSourceRef source = NULL;
    if (count == 1) {
        TISInputSourceRef candidate = (TISInputSourceRef)CFArrayGetValueAtIndex(matches, 0);
        if ([Property(candidate, kTISPropertyInputSourceID) isEqual:identifier]) {
            source = (TISInputSourceRef)CFRetain(candidate);
        }
    }
    CFRelease(matches);
    if (!source) *error = @"Exact source ID must identify one installed source; run list";
    return source;
}

static int ChangeSource(NSString *command, NSString *identifier) {
    NSString *error = nil;
    TISInputSourceRef source = CopyExactSource(identifier, &error);
    if (!source) return Failure(command, error, 2);
    NSDictionary *before = SourceMetadata(source);
    id previousCurrent = CurrentMetadata();
    BOOL enable = [command isEqualToString:@"enable"];
    BOOL permitted = [Property(source, kTISPropertyInputSourceCategory) isEqual:(__bridge id)kTISCategoryKeyboardInputSource];
    if (enable) permitted = permitted && [Property(source, kTISPropertyInputSourceIsEnableCapable) isEqual:@YES];
    else permitted = permitted && [Property(source, kTISPropertyInputSourceIsEnabled) isEqual:@YES]
        && [Property(source, kTISPropertyInputSourceIsSelectCapable) isEqual:@YES];
    if (!permitted) {
        CFRelease(source);
        return Output(@{@"command": command, @"ok": @NO, @"source_id": identifier, @"source_before": before,
                        @"error": enable ? @"Source must be enable-capable and in the keyboard category"
                                          : @"Source must already be enabled, selectable, and in the keyboard category"}, 2);
    }

    OSStatus apiStatus = enable ? TISEnableInputSource(source) : TISSelectInputSource(source);
    CFRelease(source);
    source = CopyExactSource(identifier, &error);
    id after = source ? SourceMetadata(source) : (id)NSNull.null;
    if (source) CFRelease(source);
    id current = CurrentMetadata();
    BOOL observed = enable ? ([after isKindOfClass:NSDictionary.class] && [after[@"enabled"] isEqual:@YES])
        : ([current isKindOfClass:NSDictionary.class] && [current[@"source_id"] isEqual:identifier]);
    BOOL success = apiStatus == noErr && observed;
    NSMutableDictionary *result = [@{@"command": command, @"ok": @(success), @"source_id": identifier,
        @"os_status": @(apiStatus), @"api_accepted": @(apiStatus == noErr), @"readback_verified": @(observed),
        @"source_before": before, @"source_after": after, @"current_before": previousCurrent,
        @"current_after": current, @"target_composition_ack": @NO} mutableCopy];
    if (!success) result[@"error"] = apiStatus == noErr ? @"TIS accepted the request but immediate readback did not verify it; inspect current/list before proceeding"
                                                        : @"TIS returned an error; inspect os_status and readback";
    return Output(result, success ? 0 : (apiStatus == noErr ? 3 : 1));
}

static int RegisterBundle(NSString *path) {
    if (!path.isAbsolutePath) return Failure(@"register", @"Input method bundle path must be absolute", 2);
    NSString *resolved = path.stringByStandardizingPath.stringByResolvingSymlinksInPath;
    NSString *userInputMethods = [NSHomeDirectory() stringByAppendingPathComponent:@"Library/Input Methods"];
    NSArray *supportedParents = @[userInputMethods.stringByStandardizingPath.stringByResolvingSymlinksInPath,
                                 @"/Library/Input Methods".stringByResolvingSymlinksInPath];
    if (![supportedParents containsObject:resolved.stringByDeletingLastPathComponent]) {
        return Failure(@"register", @"Input method must already be installed directly in ~/Library/Input Methods or /Library/Input Methods", 2);
    }
    BOOL directory = NO;
    NSFileManager *manager = NSFileManager.defaultManager;
    if (![manager fileExistsAtPath:resolved isDirectory:&directory] || !directory || ![resolved.pathExtension isEqualToString:@"app"]) {
        return Failure(@"register", @"Path must name an existing .app input method bundle", 2);
    }
    NSBundle *bundle = [NSBundle bundleWithPath:resolved];
    NSDictionary *info = bundle.infoDictionary;
    NSString *identifier = bundle.bundleIdentifier;
    if (!identifier.length || ![info[@"InputMethodConnectionName"] isKindOfClass:NSString.class]
        || ![info[@"InputMethodConnectionName"] length]
        || ![info[@"InputMethodServerControllerClass"] isKindOfClass:NSString.class]
        || ![info[@"InputMethodServerControllerClass"] length]
        || !bundle.executablePath || ![manager isExecutableFileAtPath:bundle.executablePath]) {
        return Failure(@"register", @"Bundle must have an executable, bundle ID, IMK connection name and controller class", 2);
    }
    id previousCurrent = CurrentMetadata();
    NSURL *url = [NSURL fileURLWithPath:resolved isDirectory:YES];
    OSStatus apiStatus = TISRegisterInputSource((__bridge CFURLRef)url);
    NSArray *all = AllMetadata();
    NSMutableArray *registered = [NSMutableArray array];
    for (NSDictionary *entry in all) {
        if ([entry[@"bundle_id"] isEqual:identifier]) [registered addObject:entry];
    }
    BOOL observed = registered.count > 0;
    BOOL success = apiStatus == noErr && observed;
    NSMutableDictionary *result = [@{@"command": @"register", @"ok": @(success), @"bundle_path": resolved,
        @"bundle_id": identifier, @"os_status": @(apiStatus), @"api_accepted": @(apiStatus == noErr),
        @"sources_with_bundle_id": registered, @"readback_verified": @(observed),
        @"readback_scope": @"bundle_id_presence_not_bundle_version_or_path",
        @"current_before": previousCurrent, @"current_after": CurrentMetadata(), @"target_composition_ack": @NO} mutableCopy];
    if (!success) result[@"error"] = apiStatus == noErr ? @"TIS accepted registration but immediate enumeration did not find the bundle ID; inspect list before proceeding"
                                                        : @"TIS registration failed; inspect os_status";
    return Output(result, success ? 0 : (apiStatus == noErr ? 3 : 1));
}

int main(void) {
    @autoreleasepool {
        NSArray<NSString *> *arguments = NSProcessInfo.processInfo.arguments;
        NSString *command = arguments.count > 1 ? arguments[1] : @"help";
        if ([command isEqualToString:@"help"] || [command isEqualToString:@"--help"]) {
            puts("Usage: ime-source current | list | register ABS_BUNDLE.app | enable SOURCE_ID | select SOURCE_ID | restore SOURCE_ID");
            return arguments.count > 1 ? 0 : 2;
        }
        if (([command isEqualToString:@"current"] || [command isEqualToString:@"list"]) && arguments.count == 2) {
            id current = CurrentMetadata();
            if ([command isEqualToString:@"current"]) {
                return Output(@{@"command": command, @"ok": @([current isKindOfClass:NSDictionary.class]), @"current": current},
                              [current isKindOfClass:NSDictionary.class] ? 0 : 1);
            }
            NSArray *sources = AllMetadata();
            return Output(@{@"command": command, @"ok": @(sources != nil), @"include_disabled": @YES,
                            @"current": current, @"sources": sources ?: @[]}, sources ? 0 : 1);
        }
        if (arguments.count == 3 && arguments[2].length) {
            if ([command isEqualToString:@"register"]) return RegisterBundle(arguments[2]);
            if ([@[@"enable", @"select", @"restore"] containsObject:command]) return ChangeSource(command, arguments[2]);
        }
        return Failure(command, @"Invalid arguments; use --help. restore selects the explicitly supplied saved source ID", 2);
    }
}
