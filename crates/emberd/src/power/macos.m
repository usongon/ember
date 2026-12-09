// Narrow C ABI for the LaunchAgent. All returned readings are value types.
#import <Foundation/Foundation.h>
#import <CoreGraphics/CoreGraphics.h>
#import <IOKit/pwr_mgt/IOPMLib.h>
#import <IOKit/pwr_mgt/IOPM.h>
#import <IOKit/ps/IOPowerSources.h>
#import <IOKit/ps/IOPSKeys.h>
#import <notify.h>
#import <unistd.h>

static int booleanValue(CFTypeRef value) {
    if (value == kCFBooleanTrue) return 1;
    if (value == kCFBooleanFalse) return 0;
    return -1;
}

static int numberValue(CFTypeRef value) {
    int result;
    if (value && CFGetTypeID(value) == CFNumberGetTypeID() &&
        CFNumberGetValue(value, kCFNumberIntType, &result)) return result;
    return -1;
}

static CFTypeRef copyProperty(io_registry_entry_t entry, CFStringRef key) {
    if (!entry) return NULL;
    CFTypeRef value = IORegistryEntryCreateCFProperty(entry, key, kCFAllocatorDefault, 0);
    IOObjectRelease(entry);
    return value;
}

static int rootBoolean(CFStringRef key) {
    io_service_t root = IOServiceGetMatchingService(kIOMainPortDefault, IOServiceMatching("IOPMrootDomain"));
    CFTypeRef value = copyProperty(root, key);
    int result = booleanValue(value);
    if (value) CFRelease(value);
    return result;
}

int ember_lid_closed(void) {
    return rootBoolean(CFSTR(kAppleClamshellStateKey));
}

// Empty power-source lists also occur while powerd or the battery initializes.
// Positively identify a desktop before reporting a battery-free AC sample.
static BOOL desktopModel(io_registry_entry_t entry, CFStringRef key) {
    id value = CFBridgingRelease(copyProperty(entry, key));
    NSString *model = nil;
    if ([value isKindOfClass:[NSData class]]) {
        model = [[NSString alloc] initWithData:value encoding:NSUTF8StringEncoding];
    } else if ([value isKindOfClass:[NSString class]]) {
        model = value;
    }
    for (NSString *prefix in @[@"Mac mini", @"Macmini", @"Mac Studio", @"Mac Pro", @"MacPro", @"iMac"]) {
        if ([model hasPrefix:prefix]) return YES;
    }
    return NO;
}

static BOOL isDesktop(void) {
    return desktopModel(IORegistryEntryFromPath(kIOMainPortDefault, "IODeviceTree:/product"),
                        CFSTR("product-name")) ||
           desktopModel(IOServiceGetMatchingService(kIOMainPortDefault, IOServiceMatching("IOPlatformExpertDevice")),
                        CFSTR("model"));
}

struct BatteryReading {
    int ac;
    int present;
    int capacity;
    int maximum;
    int64_t current_ma;
};

static int64_t batteryCurrent(CFTypeRef value) {
    int64_t ma;
    if (value && CFGetTypeID(value) == CFNumberGetTypeID() && !CFNumberIsFloatType(value) &&
        CFNumberGetValue(value, kCFNumberSInt64Type, &ma)) return ma;
    return INT64_MIN;
}

int64_t ember_instant_battery_current(void) {
    io_service_t battery = IOServiceGetMatchingService(kIOMainPortDefault, IOServiceMatching("AppleSmartBattery"));
    CFTypeRef value = copyProperty(battery, CFSTR("InstantAmperage"));
    int64_t current = batteryCurrent(value);
    if (value) CFRelease(value);
    return current;
}

struct BatteryReading ember_battery(void) {
    @autoreleasepool {
        struct BatteryReading reading = {-1, -1, -1, -1, INT64_MIN};
        CFTypeRef snapshot = IOPSCopyPowerSourcesInfo();
        if (!snapshot) return reading;
        CFStringRef source = IOPSGetProvidingPowerSourceType(snapshot);
        if (source && CFEqual(source, CFSTR(kIOPMACPowerKey))) reading.ac = 1;
        if (source && CFEqual(source, CFSTR(kIOPMBatteryPowerKey))) reading.ac = 0;
        CFArrayRef sources = IOPSCopyPowerSourcesList(snapshot);
        if (sources) {
            CFIndex count = CFArrayGetCount(sources);
            // A UPS-only sample does not establish wall power or an internal charge.
            if (count == 0 && reading.ac == 1 && isDesktop()) reading.present = 0;
            for (CFIndex i = 0; i < count; i++) {
                CFDictionaryRef desc = IOPSGetPowerSourceDescription(snapshot, CFArrayGetValueAtIndex(sources, i));
                if (!desc) continue;
                CFTypeRef type = CFDictionaryGetValue(desc, CFSTR(kIOPSTypeKey));
                if (!type || !CFEqual(type, CFSTR(kIOPSInternalBatteryType))) continue;
                if (booleanValue(CFDictionaryGetValue(desc, CFSTR(kIOPSIsPresentKey))) != 1) continue;
                reading.present = 1;
                reading.capacity = numberValue(CFDictionaryGetValue(desc, CFSTR(kIOPSCurrentCapacityKey)));
                reading.maximum = numberValue(CFDictionaryGetValue(desc, CFSTR(kIOPSMaxCapacityKey)));
                // powerd publishes signed average battery mA in this description.
                reading.current_ma = batteryCurrent(CFDictionaryGetValue(desc, CFSTR(kIOPSCurrentKey)));
                break;
            }
            CFRelease(sources);
        }
        CFRelease(snapshot);
        return reading;
    }
}

// Online includes sleeping and mirrored displays that the active list can omit.
// Never infer a disconnected monitor from a failed or truncated display query.
int ember_external_display(void) {
    CGDirectDisplayID displays[64];
    uint32_t count = 0;
    CGError err = CGGetOnlineDisplayList(64, displays, &count);
    if (err != kCGErrorSuccess || count >= 64) return -1;
    if (count == 0) {
        // Corroborate a headless, closed-lid session with the OS clamshell policy.
        return rootBoolean(CFSTR(kAppleClamshellCausesSleepKey)) == 1 ? 0 : -1;
    }
    for (uint32_t i = 0; i < count; i++) {
        if (displays[i] == kCGNullDirectDisplay || !CGDisplayIsOnline(displays[i])) return -1;
        if (!CGDisplayIsBuiltin(displays[i])) return 1;
    }
    return 0;
}

// The LaunchAgent runs outside Ember.app, so read the app’s language preferences.
int ember_prefers_simplified_chinese(void) {
    @autoreleasepool {
        NSUserDefaults *defaults = [[NSUserDefaults alloc] initWithSuiteName:@"com.usongon.ember"];
        NSArray *languages = [defaults stringArrayForKey:@"AppleLanguages"];
        NSArray *matches = [NSBundle preferredLocalizationsFromArray:@[@"en", @"zh-Hans"]
            forPreferences:languages.count ? languages : NSLocale.preferredLanguages];
        return [matches.firstObject isEqualToString:@"zh-Hans"];
    }
}

int ember_thermal_state(void) {
    @autoreleasepool {
        return (int)NSProcessInfo.processInfo.thermalState;
    }
}

// Same dictionary and key printed by Apple's pmset show_system_power_settings.
// This exported SPI is optional: a missing symbol, key, or bad type is unknown.
extern CFDictionaryRef IOPMCopySystemPowerSettings(void) __attribute__((weak_import));
int ember_sleep_disabled(void) {
    if (!IOPMCopySystemPowerSettings) return -1;
    CFDictionaryRef settings = IOPMCopySystemPowerSettings();
    if (!settings) return -1;
    int result = booleanValue(CFDictionaryGetValue(settings, CFSTR("SleepDisabled")));
    CFRelease(settings);
    return result;
}

int ember_request_sleep(void) {
    // IOPMSleepSystem authorizes root or the current console user. Ember uses
    // only the latter path, including when someone manually launches the daemon.
    if (geteuid() == 0) return kIOReturnNotPrivileged;
    io_connect_t port = IOPMFindPowerManagement(kIOMainPortDefault);
    if (!port) return kIOReturnNotReady;
    IOReturn result = IOPMSleepSystem(port);
    IOServiceClose(port);
    return result;
}

int ember_create_idle_assertion(IOPMAssertionID *result) {
    return IOPMAssertionCreateWithName(kIOPMAssertionTypePreventUserIdleSystemSleep,
        kIOPMAssertionLevelOn, CFSTR("Ember is keeping the Mac awake for active work"), result);
}

int ember_idle_assertion_level(IOPMAssertionID assertion) {
    CFDictionaryRef properties = IOPMAssertionCopyProperties(assertion);
    if (!properties) return -1;
    CFTypeRef type = CFDictionaryGetValue(properties, kIOPMAssertionTypeKey);
    int level = numberValue(CFDictionaryGetValue(properties, kIOPMAssertionLevelKey));
    int result = -1;
    if (type && CFEqual(type, kIOPMAssertionTypePreventUserIdleSystemSleep)) {
        if (level == kIOPMAssertionLevelOn) result = 1;
        if (level == kIOPMAssertionLevelOff) result = 0;
    }
    CFRelease(properties);
    return result;
}

typedef void (*Callback)(void *);
@interface EmberPowerObserver : NSObject {
@public
    void *context;
    Callback change;
    Callback cleanup;
    int powerToken;
}
- (void)changed;
- (void)thermalChanged:(NSNotification *)notification;
@end

@implementation EmberPowerObserver
- (void)changed {
    change(context);
}
- (void)thermalChanged:(NSNotification *)notification {
    (void)notification;
    [self changed];
}
- (void)dealloc {
    if (powerToken != NOTIFY_TOKEN_INVALID) notify_cancel(powerToken);
    [NSNotificationCenter.defaultCenter removeObserver:self];
    cleanup(context);
}
@end

// Takes ownership of the Rust callback even on failure. A weak observer is
// promoted while executing, so an in-flight callback keeps its context alive.
void *ember_watch_power(void *context, Callback change, Callback cleanup) {
    @autoreleasepool {
        EmberPowerObserver *observer = [[EmberPowerObserver alloc] init];
        if (!observer) { cleanup(context); return NULL; }
        observer->context = context;
        observer->change = change;
        observer->cleanup = cleanup;
        observer->powerToken = NOTIFY_TOKEN_INVALID;
        __weak EmberPowerObserver *weakObserver = observer;
        int token;
        uint32_t status = notify_register_dispatch(kIOPSNotifyTimeRemaining, &token,
            dispatch_get_global_queue(QOS_CLASS_UTILITY, 0), ^(int unused) {
                (void)unused;
                [weakObserver changed];
            });
        if (status != NOTIFY_STATUS_OK) return NULL;
        observer->powerToken = token;
        NSProcessInfo *info = NSProcessInfo.processInfo;
        (void)info.thermalState; // Enables thermal notifications for this process.
        [NSNotificationCenter.defaultCenter addObserver:observer selector:@selector(thermalChanged:)
            name:NSProcessInfoThermalStateDidChangeNotification object:info];
        return (__bridge_retained void *)observer;
    }
}

void ember_unwatch_power(void *observer) {
    @autoreleasepool {
        (void)CFBridgingRelease(observer);
    }
}
