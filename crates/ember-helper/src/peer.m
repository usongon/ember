#import <Foundation/Foundation.h>
#import <Security/Security.h>
#include <bsm/libbsm.h>
#include <errno.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

// Use the connected socket for both checks. The runtime requirement validates
// the executing image even when the installed executable's path is user-writable.
int ember_verify_peer(int fd, uid_t expected_uid, const char *cdhash) {
    uid_t uid;
    gid_t gid;
    if (getpeereid(fd, &uid, &gid) < 0) return errno;
    if (uid != expected_uid) return EACCES;

    audit_token_t token;
    socklen_t size = sizeof(token);
    if (getsockopt(fd, SOL_LOCAL, LOCAL_PEERTOKEN, &token, &size) < 0) return errno;
    if (size != sizeof(token) || audit_token_to_euid(token) != expected_uid) return EACCES;

    @autoreleasepool {
        NSDictionary *attributes = @{
            (__bridge NSString *)kSecGuestAttributeAudit: [NSData dataWithBytes:&token length:size]
        };
        SecCodeRef code = NULL;
        OSStatus status = SecCodeCopyGuestWithAttributes(NULL, (__bridge CFDictionaryRef)attributes,
                                                        kSecCSDefaultFlags, &code);
        if (status != errSecSuccess) return status;
        // cdhash is exactly 40 hex digits, validated by the Rust argument parser.
        NSString *rule = [NSString stringWithFormat:@"cdhash H\"%s\"", cdhash];
        SecRequirementRef requirement = NULL;
        status = SecRequirementCreateWithString((__bridge CFStringRef)rule, kSecCSDefaultFlags, &requirement);
        if (status == errSecSuccess) {
            status = SecCodeCheckValidity(code, kSecCSDefaultFlags, requirement);
            CFRelease(requirement);
        }
        CFRelease(code);
        return status;
    }
}
