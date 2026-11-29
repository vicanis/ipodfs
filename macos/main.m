#import <Cocoa/Cocoa.h>
#import <AudioToolbox/AudioToolbox.h>
#import <DiskArbitration/DiskArbitration.h>
#import <IOKit/IOKitLib.h>

#include <math.h>
#include <stdint.h>
#include <sys/stat.h>

typedef uint32_t (*AudioProbe)(const char *, uint32_t *);
typedef void (*ImportProgress)(void *, size_t, size_t, const char *);
extern char *ipod_prepare(const char *, const char *, const char *);
extern char *ipod_import(const char *, const char *, const char *, const char *const *,
                         size_t, AudioProbe, ImportProgress, void *);
extern void ipod_free(char *);

static NSString * const LoginLabel = @"local.ipodfs.shuffle.login";

static uint32_t playbackFormat(AudioFileTypeID container, const AudioStreamBasicDescription *stream) {
    if (stream->mChannelsPerFrame < 1 || stream->mChannelsPerFrame > 2
        || stream->mSampleRate <= 0 || !isfinite(stream->mSampleRate)) return 0;
    AudioFormatID codec = stream->mFormatID;
    BOOL aac = codec == kAudioFormatMPEG4AAC || codec == kAudioFormatMPEG4AAC_HE
        || codec == kAudioFormatMPEG4AAC_HE_V2;
    if (container == kAudioFileMP3Type && codec == kAudioFormatMPEGLayer3) return 1;
    if ((container == kAudioFileM4AType || container == kAudioFileMPEG4Type)
        && (aac || codec == kAudioFormatAppleLossless)) return 2;
    if (container == kAudioFileWAVEType && codec == kAudioFormatLinearPCM) return 4;
    if ((container == kAudioFileAIFFType || container == kAudioFileAIFCType)
        && codec == kAudioFormatLinearPCM) return 5;
    return 0;
}

static OSStatus decodeAudio(AudioFileID file, const AudioStreamBasicDescription *source, uint32_t *duration) {
    ExtAudioFileRef decoder = NULL;
    OSStatus status = ExtAudioFileWrapAudioFileID(file, false, &decoder);
    if (status != noErr) return status;

    AudioStreamBasicDescription pcm = {
        .mSampleRate = source->mSampleRate,
        .mFormatID = kAudioFormatLinearPCM,
        .mFormatFlags = kAudioFormatFlagsNativeFloatPacked,
        .mBytesPerPacket = sizeof(float) * source->mChannelsPerFrame,
        .mFramesPerPacket = 1,
        .mBytesPerFrame = sizeof(float) * source->mChannelsPerFrame,
        .mChannelsPerFrame = source->mChannelsPerFrame,
        .mBitsPerChannel = 8 * sizeof(float)
    };
    status = ExtAudioFileSetProperty(decoder, kExtAudioFileProperty_ClientDataFormat, sizeof(pcm), &pcm);

    float samples[8192 * 2];
    uint64_t decoded = 0;
    while (status == noErr) {
        UInt32 frames = 8192;
        AudioBufferList buffer = {1, {{pcm.mChannelsPerFrame, frames * pcm.mBytesPerFrame, samples}}};
        status = ExtAudioFileRead(decoder, &frames, &buffer);
        if (!frames || status != noErr) break;
        decoded += frames;
    }
    ExtAudioFileDispose(decoder);
    if (status != noErr) return status;
    double ms = 1000.0 * decoded / pcm.mSampleRate;
    if (decoded == 0 || !isfinite(ms) || ms > UINT32_MAX) return kAudioFileInvalidFileError;
    *duration = (uint32_t)MAX(1.0, round(ms));
    return noErr;
}

// Some macOS environments can read audio containers without exposing
// the compressed-audio decoder. Validate packet boundaries there.
static OSStatus readAudioPackets(AudioFileID file, uint32_t *duration) {
    UInt64 count = 0;
    UInt32 largest = 0;
    Float64 seconds = 0;
    UInt32 length = sizeof(count);
    OSStatus status = AudioFileGetProperty(file, kAudioFilePropertyAudioDataPacketCount, &length, &count);
    length = sizeof(largest);
    if (status == noErr) status = AudioFileGetProperty(file, kAudioFilePropertyPacketSizeUpperBound, &length, &largest);
    length = sizeof(seconds);
    if (status == noErr) status = AudioFileGetProperty(file, kAudioFilePropertyEstimatedDuration, &length, &seconds);
    if (status != noErr) return status;

    uint8_t bytes[65536];
    AudioStreamPacketDescription descriptions[512];
    double ms = 1000.0 * seconds;
    if (!count || !largest || largest > sizeof(bytes) || count > INT64_MAX
        || !isfinite(ms) || ms <= 0 || ms > UINT32_MAX) return kAudioFileInvalidFileError;

    UInt32 batch = (UInt32)MIN(512, sizeof(bytes) / largest);
    for (UInt64 offset = 0; offset < count;) {
        UInt32 requested = (UInt32)MIN(batch, count - offset);
        UInt32 read = requested;
        UInt32 size = sizeof(bytes);
        status = AudioFileReadPacketData(file, false, &size, descriptions, (SInt64)offset, &read, bytes);
        if (status != noErr) return status;
        if (read != requested || !size) return kAudioFileInvalidFileError;
        offset += read;
    }
    *duration = (uint32_t)MAX(1.0, round(ms));
    return noErr;
}

static uint32_t probeAudio(const char *path, uint32_t *duration) {
    @autoreleasepool {
        NSURL *url = [NSURL fileURLWithFileSystemRepresentation:path isDirectory:NO relativeToURL:nil];
        NSString *ext = url.pathExtension.lowercaseString;
        if (![@[@"mp3", @"m4a", @"m4b", @"wav", @"wave", @"aif", @"aiff", @"aifc"] containsObject:ext]) {
            return 0;
        }
        AudioFileID file = NULL;
        if (AudioFileOpenURL((__bridge CFURLRef)url, kAudioFileReadPermission, 0, &file) != noErr) {
            return UINT32_MAX;
        }
        AudioFileTypeID container = 0;
        UInt32 length = sizeof(container);
        OSStatus status = AudioFileGetProperty(file, kAudioFilePropertyFileFormat, &length, &container);
        AudioStreamBasicDescription source = {0};
        length = sizeof(source);
        if (status == noErr) status = AudioFileGetProperty(file, kAudioFilePropertyDataFormat, &length, &source);
        uint32_t format = status == noErr ? playbackFormat(container, &source) : 0;
        if (format) status = decodeAudio(file, &source, duration);
        if (format && status == kAudioFormatUnsupportedDataFormatError) status = readAudioPackets(file, duration);
        AudioFileClose(file);
        return status == noErr ? format : UINT32_MAX;
    }
}

static NSString *takeResult(char *value) {
    if (!value) return nil;
    NSString *result = [NSString stringWithUTF8String:value];
    ipod_free(value);
    return result;
}

static NSString *shuffleSerial(DADiskRef disk) {
    io_registry_entry_t entry = DADiskCopyIOMedia(disk);
    NSString *serial = nil;
    while (entry) {
        NSNumber *vendor = CFBridgingRelease(IORegistryEntryCreateCFProperty(entry, CFSTR("idVendor"), kCFAllocatorDefault, 0));
        NSNumber *product = CFBridgingRelease(IORegistryEntryCreateCFProperty(entry, CFSTR("idProduct"), kCFAllocatorDefault, 0));
        if ([vendor isKindOfClass:NSNumber.class] && [product isKindOfClass:NSNumber.class]
            && vendor.intValue == 0x05ac && product.intValue == 0x1303) {
            id value = CFBridgingRelease(IORegistryEntryCreateCFProperty(entry, CFSTR("USB Serial Number"), kCFAllocatorDefault, 0));
            if ([value isKindOfClass:NSString.class] && [value length]) serial = value;
            else serial = @"";
            IOObjectRelease(entry);
            break;
        }
        io_registry_entry_t parent = IO_OBJECT_NULL;
        IORegistryEntryGetParentEntry(entry, kIOServicePlane, &parent);
        IOObjectRelease(entry);
        entry = parent;
    }
    return serial;
}

@interface App : NSObject <NSApplicationDelegate>
@property NSWindow *window;
@property NSTextField *status;
@property NSButton *eject;
@property NSButton *choose;
@property NSProgressIndicator *progress;
@property NSTextView *details;
@property NSURL *mount;
@property NSString *identity;
@property NSString *bsdName;
@property BOOL mountInvalidated;
@property NSString *storage;
@property NSMenuItem *loginMenu;
@property DASessionRef session;
@property BOOL ready;
@property BOOL busy;
@property BOOL ejecting;
- (void)importURLs:(NSArray<NSURL *> *)urls;
- (void)refresh;
- (void)diskDisappeared:(DADiskRef)disk;
- (void)showWindow;
- (void)finishEject:(NSString *)error;
@end

@interface DropArea : NSView
@property (weak) App *app;
@end

@implementation DropArea
- (NSDragOperation)draggingEntered:(id<NSDraggingInfo>)sender {
    if (!self.app.ready || self.app.busy) return NSDragOperationNone;
    return (sender.draggingSourceOperationMask & NSDragOperationCopy) ? NSDragOperationCopy : NSDragOperationNone;
}
- (BOOL)performDragOperation:(id<NSDraggingInfo>)sender {
    if (!self.app.ready || self.app.busy) return NO;
    NSArray<NSURL *> *urls = [sender.draggingPasteboard readObjectsForClasses:@[NSURL.class]
        options:@{NSPasteboardURLReadingFileURLsOnlyKey: @YES}];
    if (!urls.count) return NO;
    [self.app importURLs:urls];
    return YES;
}
@end

static void onDiskChange(DADiskRef disk, void *context) {
    (void)disk;
    [(__bridge App *)context refresh];
}

static void onDiskDisappeared(DADiskRef disk, void *context) {
    [(__bridge App *)context diskDisappeared:disk];
}

static void onMountChange(DADiskRef disk, CFArrayRef keys, void *context) {
    (void)keys;
    onDiskChange(disk, context);
}

static NSString *dissentMessage(DADissenterRef dissenter) {
    NSString *text = (__bridge NSString *)DADissenterGetStatusString(dissenter);
    return text.length ? text : [NSString stringWithFormat:@"код macOS 0x%X", DADissenterGetStatus(dissenter)];
}

static void onEject(DADiskRef disk, DADissenterRef dissenter, void *context) {
    (void)disk;
    [(__bridge App *)context finishEject:dissenter ? dissentMessage(dissenter) : nil];
}

static void onUnmount(DADiskRef disk, DADissenterRef dissenter, void *context) {
    if (dissenter) {
        onEject(disk, dissenter, context);
    } else {
        DADiskEject(disk, kDADiskEjectOptionDefault, onEject, context);
    }
}

static void onProgress(void *context, size_t item, size_t total, const char *name) {
    App *app = (__bridge App *)context;
    NSString *file = [NSString stringWithUTF8String:name] ?: @"аудиофайл";
    dispatch_async(dispatch_get_main_queue(), ^{
        app.status.stringValue = [NSString stringWithFormat:@"%zu из %zu · %@", item, total, file];
        app.progress.maxValue = total;
        app.progress.doubleValue = item - 1;
    });
}

@implementation App

- (void)applicationDidFinishLaunching:(NSNotification *)note {
    (void)note;
    [self makeWindow];
    [self makeMenu];
    NSURL *support = [NSFileManager.defaultManager URLsForDirectory:NSApplicationSupportDirectory inDomains:NSUserDomainMask].firstObject;
    self.storage = [[support URLByAppendingPathComponent:@"iPodFS" isDirectory:YES] path];

    NSNotificationCenter *workspace = NSWorkspace.sharedWorkspace.notificationCenter;
    [workspace addObserver:self selector:@selector(volumeChanged:) name:NSWorkspaceDidMountNotification object:nil];
    [workspace addObserver:self selector:@selector(volumeChanged:) name:NSWorkspaceDidUnmountNotification object:nil];
    self.session = DASessionCreate(kCFAllocatorDefault);
    if (self.session) {
        DARegisterDiskAppearedCallback(self.session, NULL, onDiskChange, (__bridge void *)self);
        DARegisterDiskDisappearedCallback(self.session, NULL, onDiskDisappeared, (__bridge void *)self);
        DARegisterDiskDescriptionChangedCallback(self.session, NULL, kDADiskDescriptionWatchVolumePath,
                                                  onMountChange, (__bridge void *)self);
        DASessionSetDispatchQueue(self.session, dispatch_get_main_queue());
    } else {
        self.status.stringValue = @"macOS не предоставила доступ к службе дисков.";
    }

    BOOL background = [NSProcessInfo.processInfo.arguments containsObject:@"--background"];
    if (!background) {
        [self showWindow];
        NSUserDefaults *settings = NSUserDefaults.standardUserDefaults;
        if (![settings objectForKey:@"LaunchAtLogin"] || [settings boolForKey:@"LaunchAtLogin"]) {
            [self setLaunchAtLogin:YES];
        }
    }
    [self refresh];
}

- (void)makeMenu {
    NSMenu *bar = [NSMenu new];
    NSMenuItem *root = [NSMenuItem new];
    [bar addItem:root];
    NSMenu *menu = [[NSMenu alloc] initWithTitle:@"iPodFS"];
    [menu addItemWithTitle:@"Показать окно" action:@selector(showWindow) keyEquivalent:@"1"].target = self;
    self.loginMenu = [menu addItemWithTitle:@"Запускать при входе" action:@selector(toggleLogin) keyEquivalent:@""];
    self.loginMenu.target = self;
    self.loginMenu.state = [NSUserDefaults.standardUserDefaults boolForKey:@"LaunchAtLogin"] ? NSControlStateValueOn : NSControlStateValueOff;
    [menu addItem:NSMenuItem.separatorItem];
    [menu addItemWithTitle:@"Завершить iPodFS" action:@selector(terminate:) keyEquivalent:@"q"];
    root.submenu = menu;

    NSMenuItem *windowItem = [NSMenuItem new];
    [bar addItem:windowItem];
    NSMenu *windowMenu = [[NSMenu alloc] initWithTitle:@"Окно"];
    [windowMenu addItemWithTitle:@"Закрыть окно" action:@selector(performClose:) keyEquivalent:@"w"];
    windowItem.submenu = windowMenu;
    NSApp.mainMenu = bar;
}

- (void)makeWindow {
    NSRect frame = NSMakeRect(0, 0, 540, 380);
    NSWindowStyleMask style = NSWindowStyleMaskTitled | NSWindowStyleMaskClosable | NSWindowStyleMaskMiniaturizable | NSWindowStyleMaskResizable;
    self.window = [[NSWindow alloc] initWithContentRect:frame styleMask:style backing:NSBackingStoreBuffered defer:NO];
    self.window.title = @"iPodFS";
    self.window.minSize = NSMakeSize(450, 340);
    self.window.releasedWhenClosed = NO;
    [self.window center];

    DropArea *area = [[DropArea alloc] initWithFrame:frame];
    area.app = self;
    [area registerForDraggedTypes:@[NSPasteboardTypeFileURL]];
    self.window.contentView = area;

    NSTextField *title = [NSTextField labelWithString:@"iPod Shuffle"];
    title.font = [NSFont systemFontOfSize:25 weight:NSFontWeightSemibold];
    self.status = [NSTextField labelWithString:@"Подключи iPod Shuffle к Mac."];
    self.status.lineBreakMode = NSLineBreakByTruncatingMiddle;

    NSBox *box = [NSBox new];
    box.boxType = NSBoxCustom;
    box.borderColor = NSColor.separatorColor;
    box.cornerRadius = 9;
    box.fillColor = NSColor.controlBackgroundColor;
    NSTextField *hint = [NSTextField labelWithString:@"Перетащи сюда музыку или папки"];
    hint.font = [NSFont systemFontOfSize:16 weight:NSFontWeightMedium];
    self.choose = [NSButton buttonWithTitle:@"Выбрать файлы…" target:self action:@selector(chooseFiles)];
    self.choose.enabled = NO;
    NSStackView *dropContent = [NSStackView stackViewWithViews:@[hint, self.choose]];
    dropContent.orientation = NSUserInterfaceLayoutOrientationVertical;
    dropContent.alignment = NSLayoutAttributeCenterX;
    dropContent.translatesAutoresizingMaskIntoConstraints = NO;
    [box.contentView addSubview:dropContent];
    [NSLayoutConstraint activateConstraints:@[
        [dropContent.centerXAnchor constraintEqualToAnchor:box.contentView.centerXAnchor],
        [dropContent.centerYAnchor constraintEqualToAnchor:box.contentView.centerYAnchor],
        [box.heightAnchor constraintGreaterThanOrEqualToConstant:104],
    ]];

    self.details = [NSTextView new];
    self.details.editable = NO;
    self.details.richText = NO;
    self.details.font = [NSFont systemFontOfSize:13];
    self.details.textContainerInset = NSMakeSize(7, 7);
    self.details.verticallyResizable = YES;
    self.details.autoresizingMask = NSViewWidthSizable;
    self.details.textContainer.widthTracksTextView = YES;
    NSScrollView *scroll = [NSScrollView new];
    scroll.borderType = NSBezelBorder;
    scroll.hasVerticalScroller = YES;
    scroll.autohidesScrollers = YES;
    scroll.documentView = self.details;
    [scroll.heightAnchor constraintGreaterThanOrEqualToConstant:65].active = YES;

    self.progress = [NSProgressIndicator new];
    self.progress.style = NSProgressIndicatorStyleBar;
    self.progress.indeterminate = NO;
    self.progress.displayedWhenStopped = YES;
    self.eject = [NSButton buttonWithTitle:@"Извлечь iPod" target:self action:@selector(ejectDevice)];
    self.eject.enabled = NO;
    NSStackView *footer = [NSStackView stackViewWithViews:@[self.progress, self.eject]];
    footer.alignment = NSLayoutAttributeCenterY;
    [self.eject setContentHuggingPriority:NSLayoutPriorityRequired forOrientation:NSLayoutConstraintOrientationHorizontal];

    NSStackView *stack = [NSStackView stackViewWithViews:@[title, self.status, box, scroll, footer]];
    stack.orientation = NSUserInterfaceLayoutOrientationVertical;
    stack.alignment = NSLayoutAttributeLeading;
    stack.spacing = 11;
    stack.translatesAutoresizingMaskIntoConstraints = NO;
    [area addSubview:stack];
    [NSLayoutConstraint activateConstraints:@[
        [stack.leadingAnchor constraintEqualToAnchor:area.leadingAnchor constant:24],
        [stack.trailingAnchor constraintEqualToAnchor:area.trailingAnchor constant:-24],
        [stack.topAnchor constraintEqualToAnchor:area.topAnchor constant:19],
        [stack.bottomAnchor constraintEqualToAnchor:area.bottomAnchor constant:-20],
        [self.status.widthAnchor constraintEqualToAnchor:stack.widthAnchor],
        [box.widthAnchor constraintEqualToAnchor:stack.widthAnchor],
        [scroll.widthAnchor constraintEqualToAnchor:stack.widthAnchor],
        [footer.widthAnchor constraintEqualToAnchor:stack.widthAnchor],
    ]];
}

- (void)showWindow {
    [NSApp setActivationPolicy:NSApplicationActivationPolicyRegular];
    [self.window makeKeyAndOrderFront:nil];
    [NSApp activateIgnoringOtherApps:YES];
}

- (BOOL)applicationShouldHandleReopen:(NSApplication *)sender hasVisibleWindows:(BOOL)visible {
    (void)sender;
    (void)visible;
    [self showWindow];
    return YES;
}

- (NSApplicationTerminateReply)applicationShouldTerminate:(NSApplication *)sender {
    (void)sender;
    return self.busy ? NSTerminateCancel : NSTerminateNow;
}

- (void)volumeChanged:(NSNotification *)event {
    if ([event.name isEqualToString:NSWorkspaceDidUnmountNotification]
        && [event.userInfo[NSWorkspaceVolumeURLKey] isEqual:self.mount]) {
        self.mountInvalidated = YES;
    }
    [self refresh];
}

- (void)diskDisappeared:(DADiskRef)disk {
    const char *name = DADiskGetBSDName(disk);
    if (name && [self.bsdName isEqualToString:[NSString stringWithUTF8String:name]]) {
        self.mountInvalidated = YES;
    }
    [self refresh];
}

- (void)refresh {
    if (!self.session || self.busy || self.ejecting) return;
    BOOL invalidated = self.mountInvalidated;
    self.mountInvalidated = NO;
    NSURL *found = nil;
    NSString *identity = nil;
    NSString *bsdName = nil;
    NSArray *keys = @[NSURLVolumeUUIDStringKey];
    NSArray<NSURL *> *volumes = [NSFileManager.defaultManager mountedVolumeURLsIncludingResourceValuesForKeys:keys options:0];
    for (NSURL *volume in volumes) {
        DADiskRef disk = DADiskCreateFromVolumePath(kCFAllocatorDefault, self.session, (__bridge CFURLRef)volume);
        if (!disk) continue;
        NSString *serial = shuffleSerial(disk);
        if (!serial) {
            DADiskRef whole = DADiskCopyWholeDisk(disk);
            if (whole) {
                serial = shuffleSerial(whole);
                CFRelease(whole);
            }
        }
        const char *bsd = DADiskGetBSDName(disk);
        if (serial && bsd) bsdName = [NSString stringWithUTF8String:bsd];
        CFRelease(disk);
        if (!serial) continue;
        found = volume;
        NSString *uuid = nil;
        [volume getResourceValue:&uuid forKey:NSURLVolumeUUIDStringKey error:nil];
        if (uuid.length && serial.length) identity = [NSString stringWithFormat:@"%@-%@", serial, uuid];
        else identity = serial.length ? serial : uuid;
        if ([found isEqual:self.mount] && [identity isEqualToString:self.identity]) break;
    }
    if (!found) {
        if (self.mount) {
            self.mount = nil;
            self.identity = nil;
            self.bsdName = nil;
            self.ready = NO;
            self.status.stringValue = @"iPod отключён.";
            [self updateControls];
        }
        return;
    }
    if (!invalidated && [found isEqual:self.mount] && [bsdName isEqualToString:self.bsdName]
        && (identity == self.identity || [identity isEqualToString:self.identity])) return;
    self.mount = found;
    self.identity = identity;
    self.bsdName = bsdName;
    self.ready = NO;
    self.details.string = @"";
    [self showWindow];
    if (!identity.length) {
        self.status.stringValue = @"Не удалось определить идентификатор iPod.";
        [self updateControls];
        return;
    }
    self.busy = YES;
    self.status.stringValue = @"Проверка базы на iPod…";
    [self updateControls];
    dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
        NSString *error = takeResult(ipod_prepare(found.fileSystemRepresentation, self.storage.fileSystemRepresentation, identity.UTF8String));
        dispatch_async(dispatch_get_main_queue(), ^{
            self.ready = error == nil;
            self.busy = NO;
            self.status.stringValue = error ? @"База iPod недоступна." : @"iPod подключён.";
            if (error) self.details.string = error;
            [self updateControls];
            [self refresh];
        });
    });
}

- (void)updateControls {
    self.choose.enabled = self.ready && !self.busy;
    self.eject.enabled = self.mount && !self.busy && !self.ejecting;
}

- (void)chooseFiles {
    NSOpenPanel *panel = [NSOpenPanel openPanel];
    panel.canChooseDirectories = YES;
    panel.canChooseFiles = YES;
    panel.allowsMultipleSelection = YES;
    [panel beginSheetModalForWindow:self.window completionHandler:^(NSModalResponse response) {
        if (response == NSModalResponseOK) [self importURLs:panel.URLs];
    }];
}

- (void)importURLs:(NSArray<NSURL *> *)urls {
    if (!self.ready || self.busy || !urls.count) return;
    NSURL *mount = self.mount;
    NSString *identity = self.identity;
    self.busy = YES;
    self.status.stringValue = @"Подготовка импорта…";
    self.details.string = @"";
    self.progress.doubleValue = 0;
    [self updateControls];
    dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
        const char **paths = calloc(urls.count, sizeof(*paths));
        size_t count = 0;
        if (paths) {
            for (NSURL *url in urls) {
                const char *entry = url.fileSystemRepresentation;
                if (entry) paths[count++] = entry;
            }
        }
        NSString *result = count ? takeResult(ipod_import(mount.fileSystemRepresentation, self.storage.fileSystemRepresentation,
                identity.UTF8String, paths, count, probeAudio, onProgress, (__bridge void *)self))
            : @"Не удалось прочитать пути к файлам.";
        free(paths);
        dispatch_async(dispatch_get_main_queue(), ^{
            self.status.stringValue = @"Результат импорта";
            self.details.string = result ?: @"";
            self.progress.doubleValue = 0;
            self.busy = NO;
            [self updateControls];
            [self refresh];
        });
    });
}

- (void)ejectDevice {
    if (!self.mount || self.busy || self.ejecting) return;
    DADiskRef disk = DADiskCreateFromVolumePath(kCFAllocatorDefault, self.session, (__bridge CFURLRef)self.mount);
    if (!disk) { [self refresh]; return; }
    DADiskRef whole = DADiskCopyWholeDisk(disk);
    CFRelease(disk);
    if (!whole) { [self finishEject:@"диск недоступен"]; return; }
    self.ejecting = YES;
    self.ready = NO;
    self.status.stringValue = @"Извлечение iPod…";
    [self updateControls];
    DADiskUnmount(whole, kDADiskUnmountOptionWhole, onUnmount, (__bridge void *)self);
    CFRelease(whole);
}

- (void)finishEject:(NSString *)error {
    self.ejecting = NO;
    self.mount = nil;
    self.identity = nil;
    self.bsdName = nil;
    self.ready = NO;
    if (error) {
        self.status.stringValue = [NSString stringWithFormat:@"Не удалось извлечь iPod. %@", error];
        [self refresh];
        if (self.mount) self.details.string = [NSString stringWithFormat:@"Не удалось извлечь iPod. %@", error];
    } else {
        self.status.stringValue = @"iPod извлечён. Кабель можно отключить.";
    }
    [self updateControls];
}

- (void)toggleLogin {
    [self setLaunchAtLogin:self.loginMenu.state != NSControlStateValueOn];
}

- (void)setLaunchAtLogin:(BOOL)enabled {
    NSFileManager *fm = NSFileManager.defaultManager;
    NSURL *agents = [fm.homeDirectoryForCurrentUser URLByAppendingPathComponent:@"Library/LaunchAgents" isDirectory:YES];
    NSURL *plist = [agents URLByAppendingPathComponent:[LoginLabel stringByAppendingString:@".plist"]];
    NSError *error = nil;
    if (enabled) {
        if ([fm createDirectoryAtURL:agents withIntermediateDirectories:YES attributes:nil error:&error]) {
            NSDictionary *config = @{@"Label": LoginLabel, @"RunAtLoad": @YES,
                @"LimitLoadToSessionType": @"Aqua",
                @"ProgramArguments": @[@"/usr/bin/open", @"-g", @"-a", NSBundle.mainBundle.bundlePath, @"--args", @"--background"]};
            NSData *data = [NSPropertyListSerialization dataWithPropertyList:config
                format:NSPropertyListXMLFormat_v1_0 options:0 error:&error];
            if (data && ![data isEqualToData:[NSData dataWithContentsOfURL:plist]]) {
                [data writeToURL:plist options:NSDataWritingAtomic error:&error];
            }
        }
    } else if ([fm fileExistsAtPath:plist.path]) {
        [fm removeItemAtURL:plist error:&error];
    }
    if (error) {
        NSAlert *alert = [NSAlert new];
        alert.messageText = @"Не удалось изменить запуск при входе";
        alert.informativeText = error.localizedDescription;
        [alert beginSheetModalForWindow:self.window completionHandler:nil];
    } else {
        [NSUserDefaults.standardUserDefaults setBool:enabled forKey:@"LaunchAtLogin"];
        self.loginMenu.state = enabled ? NSControlStateValueOn : NSControlStateValueOff;
    }
}
@end

int main(void) {
    @autoreleasepool {
        NSApplication *application = NSApplication.sharedApplication;
        App *delegate = [App new];
        application.delegate = delegate;
        [application setActivationPolicy:NSApplicationActivationPolicyAccessory];
        [application run];
        if (delegate.session) {
            DASessionSetDispatchQueue(delegate.session, NULL);
            CFRelease(delegate.session);
        }
    }
    return 0;
}
