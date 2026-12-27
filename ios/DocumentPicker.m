#import <UIKit/UIKit.h>
#import <UniformTypeIdentifiers/UniformTypeIdentifiers.h>
#import <dispatch/dispatch.h>
#include <string.h>

static UIViewController *activeRoot(void) {
    for (UIScene *scene in UIApplication.sharedApplication.connectedScenes) {
        if ([scene isKindOfClass:UIWindowScene.class] &&
            [scene.session.role isEqualToString:UIWindowSceneSessionRoleApplication] &&
            scene.activationState == UISceneActivationStateForegroundActive) {
            UIViewController *root = ((UIWindowScene *)scene).keyWindow.rootViewController;
            if (root.viewIfLoaded.window && !root.presentedViewController) return root;
        }
    }
    return nil;
}

// The Rust worker waits for presentation, not for the recipient to finish sharing.
int cs_send_text(const unsigned char *bytes, size_t length, int share) {
    @autoreleasepool {
        if (NSThread.isMainThread) return 0;
        NSString *text = [[NSString alloc] initWithBytes:bytes length:length
                                                 encoding:NSUTF8StringEncoding];
        if (!text) return 0;
        __block BOOL sent = NO;
        dispatch_sync(dispatch_get_main_queue(), ^{
            UIViewController *root = activeRoot();
            if (!root) return;
            if (!share) {
                UIPasteboard *clipboard = UIPasteboard.generalPasteboard;
                NSInteger previous = clipboard.changeCount;
                clipboard.string = text;
                sent = clipboard.changeCount != previous;
                return;
            }
            NSURL *url = [NSURL URLWithString:text];
            if (!url) return;
            UIActivityViewController *sheet = [[UIActivityViewController alloc]
                initWithActivityItems:@[url] applicationActivities:nil];
            // UIKit requires an anchor on iPad.
            sheet.popoverPresentationController.sourceView = root.view;
            sheet.popoverPresentationController.sourceRect = CGRectMake(
                CGRectGetMidX(root.view.bounds), CGRectGetMaxY(root.view.bounds) - 1, 1, 1);
            [root presentViewController:sheet animated:YES completion:nil];
            sent = sheet.presentingViewController != nil;
        });
        return sent;
    }
}

// UIKit holds its delegates weakly. The waiting worker owns this request until
// the main queue signals completion; it never owns a view controller.
@interface CSStoragePicker : NSObject <UIDocumentPickerDelegate, UIAdaptivePresentationControllerDelegate>
@property(nonatomic, strong) dispatch_semaphore_t done;
@property(nonatomic, strong) NSURL *selection;
@property(nonatomic) BOOL finished;
@end

@implementation CSStoragePicker
- (void)finish:(NSURL *)selection {
    if (self.finished) return;
    self.finished = YES;
    self.selection = selection;
    dispatch_semaphore_signal(self.done);
}

- (void)documentPicker:(UIDocumentPickerViewController *)controller
    didPickDocumentsAtURLs:(NSArray<NSURL *> *)urls {
    [self finish:urls.firstObject];
}

- (void)documentPickerWasCancelled:(UIDocumentPickerViewController *)controller {
    [self finish:nil];
}

- (void)presentationControllerDidDismiss:(UIPresentationController *)controller {
    [self finish:nil];
}

- (BOOL)presentForExport:(NSURL *)source {
    UIViewController *root = activeRoot();
    if (!root) return NO;

    UIDocumentPickerViewController *picker = source
        ? [[UIDocumentPickerViewController alloc] initForExportingURLs:@[source] asCopy:YES]
        : [[UIDocumentPickerViewController alloc] initForOpeningContentTypes:@[UTTypeData] asCopy:YES];
    picker.delegate = self;
    picker.shouldShowFileExtensions = YES;
    [root presentViewController:picker animated:YES completion:nil];
    picker.presentationController.delegate = self;
    return picker.presentingViewController != nil;
}
@end

char *cs_cache_directory(void) {
    @autoreleasepool {
        NSURL *url = [NSFileManager.defaultManager URLForDirectory:NSCachesDirectory
                                                         inDomain:NSUserDomainMask
                                                appropriateForURL:nil
                                                           create:YES
                                                            error:NULL];
        const char *path = url.fileSystemRepresentation;
        return path ? strdup(path) : NULL;
    }
}

// Called synchronously by a Rust worker. Returns -1 on presentation failure,
// 0 on cancellation, or 1 on success. Only imports transfer a path to Rust.
int cs_document_picker(const char *exportPath, char **importedPath) {
    @autoreleasepool {
        if (NSThread.isMainThread) return -1;
        NSURL *source = exportPath
            ? [NSURL fileURLWithFileSystemRepresentation:exportPath isDirectory:NO relativeToURL:nil]
            : nil;
        CSStoragePicker *request = [CSStoragePicker new];
        request.done = dispatch_semaphore_create(0);
        __block BOOL presented;
        dispatch_sync(dispatch_get_main_queue(), ^{
            presented = [request presentForExport:source];
        });
        if (!presented) return -1;
        dispatch_semaphore_wait(request.done, DISPATCH_TIME_FOREVER);
        if (!request.selection) return 0;
        if (!exportPath) {
            const char *path = request.selection.fileSystemRepresentation;
            *importedPath = path ? strdup(path) : NULL;
        }
        return 1;
    }
}
