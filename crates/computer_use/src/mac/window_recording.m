#import <AVFoundation/AVFoundation.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#include <dlfcn.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

typedef struct {
  uint32_t phase;
  uint32_t reason;
  uint32_t width;
  uint32_t height;
  char error[512];
  double duration;
} WarpCaptureSnapshot;

enum { Starting, Live, Stopping, Finished, Failed };
enum { Requested, Limit, TargetUnavailable, CaptureFailed };

API_AVAILABLE(macos(12.3))
@interface WarpWindowCapture : NSObject <SCStreamOutput, SCStreamDelegate> {
@public
  dispatch_queue_t queue;
  WarpCaptureSnapshot snapshot;
  SCStream *stream;
  AVAssetWriter *writer;
  AVAssetWriterInput *input;
  AVAssetWriterInputPixelBufferAdaptor *adaptor;
  CVPixelBufferRef latestFrame;
  dispatch_source_t timer;
  NSString *path;
  NSString *statusKey;
  uint32_t windowID;
  int32_t ownerPID;
  uint32_t fps;
  double maxDuration;
  uint64_t maxSize;
  double startTime;
  BOOL disposed;
}
- (void)finish:(uint32_t)reason;
@end

static double hostTime(void) {
  return CMTimeGetSeconds(CMClockGetTime(CMClockGetHostTimeClock()));
}

static BOOL copyFrame(CVPixelBufferRef source, CVPixelBufferRef destination) {
  size_t width = CVPixelBufferGetWidth(source);
  size_t height = CVPixelBufferGetHeight(source);
  if (CVPixelBufferGetPixelFormatType(source) != kCVPixelFormatType_32BGRA ||
      CVPixelBufferGetWidth(destination) != width ||
      CVPixelBufferGetHeight(destination) != height ||
      CVPixelBufferGetBytesPerRow(source) < width * 4 ||
      CVPixelBufferGetBytesPerRow(destination) < width * 4) {
    return NO;
  }
  if (CVPixelBufferLockBaseAddress(source, kCVPixelBufferLock_ReadOnly) !=
      kCVReturnSuccess) {
    return NO;
  }
  if (CVPixelBufferLockBaseAddress(destination, 0) != kCVReturnSuccess) {
    CVPixelBufferUnlockBaseAddress(source, kCVPixelBufferLock_ReadOnly);
    return NO;
  }
  const uint8_t *sourceBytes = CVPixelBufferGetBaseAddress(source);
  uint8_t *destinationBytes = CVPixelBufferGetBaseAddress(destination);
  BOOL copied = sourceBytes && destinationBytes;
  if (copied) {
    for (size_t row = 0; row < height; row++) {
      memcpy(destinationBytes + row * CVPixelBufferGetBytesPerRow(destination),
             sourceBytes + row * CVPixelBufferGetBytesPerRow(source),
             width * 4);
    }
  }
  CVPixelBufferUnlockBaseAddress(destination, 0);
  CVPixelBufferUnlockBaseAddress(source, kCVPixelBufferLock_ReadOnly);
  return copied;
}

@implementation WarpWindowCapture
- (void)fail:(NSString *)message {
  snprintf(snapshot.error, sizeof(snapshot.error), "%s",
           (message ?: @"Native window capture failed").UTF8String);
  [self finish:CaptureFailed];
}

- (void)configure:(SCShareableContent *)content {
  if (disposed || snapshot.phase != Starting) {
    return;
  }
  SCWindow *target = nil;
  for (SCWindow *candidate in content.windows) {
    if (candidate.windowID == windowID &&
        candidate.owningApplication.processID == ownerPID) {
      target = candidate;
      break;
    }
  }
  if (!target || target.frame.size.width < 2 || target.frame.size.height < 2) {
    [self fail:@"The selected window is unavailable; screen capture was not "
               @"started"];
    return;
  }
  SCContentFilter *filter = [[NSClassFromString(@"SCContentFilter") alloc]
      initWithDesktopIndependentWindow:target];
  CGFloat scale = 1;
  if (@available(macOS 14.0, *)) {
    scale = filter.pointPixelScale;
  }
  snapshot.width = ((uint32_t)(target.frame.size.width * scale)) & ~1u;
  snapshot.height = ((uint32_t)(target.frame.size.height * scale)) & ~1u;
  SCStreamConfiguration *config =
      [NSClassFromString(@"SCStreamConfiguration") new];
  config.width = snapshot.width;
  config.height = snapshot.height;
  config.minimumFrameInterval = CMTimeMake(1, fps);
  config.pixelFormat = kCVPixelFormatType_32BGRA;
  config.queueDepth = 3;
  config.showsCursor = YES;
  config.scalesToFit = YES;
  config.backgroundColor = CGColorGetConstantColor(kCGColorBlack);
  if (@available(macOS 14.0, *)) {
    config.preservesAspectRatio = YES;
    config.ignoreShadowsSingleWindow = YES;
  }
  NSError *error = nil;
  writer = [[AVAssetWriter alloc] initWithURL:[NSURL fileURLWithPath:path]
                                     fileType:AVFileTypeMPEG4
                                        error:&error];
  input = [AVAssetWriterInput
      assetWriterInputWithMediaType:AVMediaTypeVideo
                     outputSettings:@{
                       AVVideoCodecKey : AVVideoCodecTypeH264,
                       AVVideoWidthKey : @(snapshot.width),
                       AVVideoHeightKey : @(snapshot.height),
                     }];
  input.expectsMediaDataInRealTime = YES;
  adaptor = [AVAssetWriterInputPixelBufferAdaptor
      assetWriterInputPixelBufferAdaptorWithAssetWriterInput:input
                                 sourcePixelBufferAttributes:@{
                                   (id)kCVPixelBufferPixelFormatTypeKey :
                                       @(kCVPixelFormatType_32BGRA),
                                   (id)
                                   kCVPixelBufferWidthKey : @(snapshot.width),
                                   (id)
                                   kCVPixelBufferHeightKey : @(snapshot.height),
                                   (id)
                                   kCVPixelBufferIOSurfacePropertiesKey : @{},
                                 }];
  if (!writer || ![writer canAddInput:input]) {
    [self fail:error.localizedDescription
                   ?: @"Cannot configure the window video encoder"];
    return;
  }
  [writer addInput:input];
  if (![writer startWriting]) {
    [self fail:writer.error.localizedDescription
                   ?: @"Cannot start the window video encoder"];
    return;
  }
  [writer startSessionAtSourceTime:kCMTimeZero];
  stream = [[NSClassFromString(@"SCStream") alloc] initWithFilter:filter
                                                    configuration:config
                                                         delegate:self];
  if (![stream addStreamOutput:self
                          type:SCStreamOutputTypeScreen
            sampleHandlerQueue:queue
                         error:&error]) {
    [self fail:error.localizedDescription];
    return;
  }
  [stream startCaptureWithCompletionHandler:^(NSError *startError) {
    dispatch_async(self->queue, ^{
      if (startError && self->snapshot.phase == Starting) {
        [self fail:startError.localizedDescription];
      }
    });
  }];
}

- (void)tick {
  if (snapshot.phase != Live) {
    return;
  }
  double elapsed = hostTime() - startTime;
  if (elapsed >= maxDuration ||
      [[[NSFileManager defaultManager] attributesOfItemAtPath:path error:nil]
          fileSize] >= maxSize) {
    [self finish:Limit];
    return;
  }
  NSArray *windows = CFBridgingRelease(
      CGWindowListCopyWindowInfo(kCGWindowListOptionIncludingWindow, windowID));
  if (windows.count != 1 ||
      [windows[0][(id)kCGWindowOwnerPID] intValue] != ownerPID) {
    [self finish:TargetUnavailable];
    return;
  }
  if (writer.status == AVAssetWriterStatusFailed) {
    [self fail:writer.error.localizedDescription];
    return;
  }
  if (latestFrame && input.readyForMoreMediaData &&
      ![adaptor appendPixelBuffer:latestFrame
             withPresentationTime:CMTimeMakeWithSeconds(elapsed, 60000)]) {
    [self fail:writer.error.localizedDescription
                   ?: @"Cannot encode a window video frame"];
  }
}

- (void)stream:(SCStream *)source
    didOutputSampleBuffer:(CMSampleBufferRef)sample
                   ofType:(SCStreamOutputType)type {
  if (disposed || (snapshot.phase != Starting && snapshot.phase != Live) ||
      type != SCStreamOutputTypeScreen || !CMSampleBufferIsValid(sample)) {
    return;
  }
  NSArray *attachments =
      (__bridge NSArray *)CMSampleBufferGetSampleAttachmentsArray(sample,
                                                                  false);
  NSNumber *status = attachments.firstObject[statusKey];
  if (!status) {
    [self fail:@"Window capture returned a frame without a capture status"];
    return;
  }
  if (status.integerValue == SCFrameStatusSuspended ||
      status.integerValue == SCFrameStatusBlank ||
      status.integerValue == SCFrameStatusStopped) {
    [self finish:TargetUnavailable];
    return;
  }
  if (status.integerValue != SCFrameStatusComplete) {
    return;
  }
  CVPixelBufferRef image = CMSampleBufferGetImageBuffer(sample);
  if (!image) {
    return;
  }
  CVPixelBufferRef copy = NULL;
  if (CVPixelBufferPoolCreatePixelBuffer(NULL, adaptor.pixelBufferPool,
                                         &copy) != kCVReturnSuccess) {
    [self fail:@"Cannot allocate the window video frame"];
    return;
  }
  // Complete the copy before returning so no GPU work retains a capture
  // surface.
  if (!copyFrame(image, copy)) {
    CVPixelBufferRelease(copy);
    [self fail:@"Cannot copy the window video frame"];
    return;
  }
  if (latestFrame) {
    CVPixelBufferRelease(latestFrame);
  }
  latestFrame = copy;
  if (snapshot.phase == Starting) {
    if (![adaptor appendPixelBuffer:latestFrame
               withPresentationTime:kCMTimeZero]) {
      [self fail:writer.error.localizedDescription
                     ?: @"Cannot encode the first window frame"];
      return;
    }
    startTime = hostTime();
    snapshot.phase = Live;
    timer = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0, queue);
    dispatch_source_set_timer(
        timer, dispatch_time(DISPATCH_TIME_NOW, NSEC_PER_SEC / fps),
        NSEC_PER_SEC / fps, NSEC_PER_MSEC);
    __weak WarpWindowCapture *weakSelf = self;
    dispatch_source_set_event_handler(timer, ^{
      [weakSelf tick];
    });
    dispatch_resume(timer);
  }
}

- (void)stream:(SCStream *)source didStopWithError:(NSError *)error {
  dispatch_async(queue, ^{
    if (self->snapshot.phase == Starting || self->snapshot.phase == Live) {
      snprintf(self->snapshot.error, sizeof(self->snapshot.error), "%s",
               error.localizedDescription.UTF8String);
      [self finish:TargetUnavailable];
    }
  });
}

- (void)finish:(uint32_t)reason {
  if (snapshot.phase == Stopping || snapshot.phase == Finished ||
      snapshot.phase == Failed) {
    return;
  }
  BOOL hadFrame = snapshot.phase == Live;
  if (reason == TargetUnavailable && !snapshot.error[0]) {
    snprintf(snapshot.error, sizeof(snapshot.error), "%s",
             "The selected window closed or became unavailable for capture");
  }
  snapshot.duration = hadFrame ? hostTime() - startTime : 0;
  snapshot.phase = Stopping;
  snapshot.reason = reason;
  if (timer) {
    dispatch_source_cancel(timer);
    timer = nil;
  }
  [stream stopCaptureWithCompletionHandler:^(NSError *error) {
    (void)error;
  }];
  stream = nil;
  if (!hadFrame || writer.status != AVAssetWriterStatusWriting) {
    [writer cancelWriting];
    snapshot.phase = Failed;
    return;
  }
  CMTime end = CMTimeMakeWithSeconds(snapshot.duration, 60000);
  [writer endSessionAtSourceTime:end];
  [input markAsFinished];
  [writer finishWritingWithCompletionHandler:^{
    dispatch_async(self->queue, ^{
      if (self->writer.status == AVAssetWriterStatusCompleted) {
        self->snapshot.phase = Finished;
      } else {
        snprintf(self->snapshot.error, sizeof(self->snapshot.error), "%s",
                 self->writer.error.localizedDescription.UTF8String);
        self->snapshot.phase = Failed;
      }
    });
  }];
}

- (void)dealloc {
  if (latestFrame) {
    CVPixelBufferRelease(latestFrame);
  }
}
@end

void *warp_window_capture_start(const char *output, uint32_t windowID,
                                int32_t pid, uint32_t fps, double duration,
                                uint64_t maxSize) {
  @autoreleasepool {
    if (@available(macOS 12.3, *)) {
      // Loading dynamically keeps whole-screen recording usable before
      // ScreenCaptureKit existed.
      static NSString *statusKey;
      static dispatch_once_t once;
      dispatch_once(&once, ^{
        void *framework = dlopen("/System/Library/Frameworks/"
                                 "ScreenCaptureKit.framework/ScreenCaptureKit",
                                 RTLD_LAZY | RTLD_LOCAL);
        NSString *__unsafe_unretained *key =
            framework ? (NSString * __unsafe_unretained *)dlsym(
                            framework, "SCStreamFrameInfoStatus")
                      : NULL;
        statusKey = key ? *key : nil;
      });
      if (!statusKey) {
        return NULL;
      }
      WarpWindowCapture *capture = [WarpWindowCapture new];
      dispatch_queue_attr_t attributes =
          dispatch_queue_attr_make_with_autorelease_frequency(
              DISPATCH_QUEUE_SERIAL, DISPATCH_AUTORELEASE_FREQUENCY_WORK_ITEM);
      capture->queue =
          dispatch_queue_create("dev.warp.window-recording", attributes);
      capture->path = [NSString stringWithUTF8String:output];
      capture->statusKey = statusKey;
      capture->windowID = windowID;
      capture->ownerPID = pid;
      capture->fps = fps;
      capture->maxDuration = duration;
      capture->maxSize = maxSize;
      [NSClassFromString(@"SCShareableContent")
          getShareableContentExcludingDesktopWindows:YES
                                 onScreenWindowsOnly:NO
                                   completionHandler:^(
                                       SCShareableContent *content,
                                       NSError *error) {
                                     dispatch_async(capture->queue, ^{
                                       if (capture->disposed ||
                                           capture->snapshot.phase !=
                                               Starting) {
                                         return;
                                       }
                                       if (error) {
                                         [capture
                                             fail:error.localizedDescription];
                                       } else {
                                         [capture configure:content];
                                       }
                                     });
                                   }];
      return (__bridge_retained void *)capture;
    }
    return NULL;
  }
}

void warp_window_capture_snapshot(void *handle, WarpCaptureSnapshot *result) {
  if (@available(macOS 12.3, *)) {
    WarpWindowCapture *capture = (__bridge WarpWindowCapture *)handle;
    dispatch_sync(capture->queue, ^{
      *result = capture->snapshot;
    });
  }
}

void warp_window_capture_stop(void *handle) {
  if (@available(macOS 12.3, *)) {
    WarpWindowCapture *capture = (__bridge WarpWindowCapture *)handle;
    dispatch_async(capture->queue, ^{
      [capture finish:Requested];
    });
  }
}

void warp_window_capture_dispose(void *handle) {
  if (@available(macOS 12.3, *)) {
    WarpWindowCapture *capture = (__bridge_transfer WarpWindowCapture *)handle;
    dispatch_sync(capture->queue, ^{
      capture->disposed = YES;
      if (capture->timer) {
        dispatch_source_cancel(capture->timer);
        capture->timer = nil;
      }
      [capture->stream stopCaptureWithCompletionHandler:^(NSError *error) {
        (void)error;
      }];
      capture->stream = nil;
      if (capture->writer.status == AVAssetWriterStatusWriting) {
        [capture->writer cancelWriting];
      }
    });
  }
}
