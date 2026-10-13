// Minimal ABI declarations adapted from DeskPad's CGVirtualDisplayPrivate.h.
// Original header created by Khaos Tian on 2021-02-17; DeskPad is MIT licensed.
// Reference: Stengo/DeskPad, c3349f0e237e000cb4826fb3ea1cdd1c44949461.
// See DeskPad-LICENSE.txt. These protocols do not link private class symbols.

#import <AppKit/AppKit.h>
#import <CoreGraphics/CoreGraphics.h>

@protocol ARDisplayDescriptor <NSObject>
- (instancetype)init;
- (void)setDispatchQueue:(dispatch_queue_t)queue;
- (void)setName:(NSString *)name;
- (void)setMaxPixelsWide:(unsigned int)width;
- (void)setMaxPixelsHigh:(unsigned int)height;
- (void)setSizeInMillimeters:(CGSize)size;
- (void)setVendorID:(unsigned int)value;
- (void)setProductID:(unsigned int)value;
- (void)setSerialNum:(unsigned int)value;
@end

@protocol ARDisplayMode <NSObject>
// Width/height follow this research device's runtime ABI (I, I), not DeskPad's Q, Q.
- (instancetype)initWithWidth:(unsigned int)width height:(unsigned int)height refreshRate:(CGFloat)rate;
@end

@protocol ARDisplaySettings <NSObject>
- (instancetype)init;
- (void)setHiDPI:(unsigned int)value;
- (void)setModes:(NSArray *)modes;
@end

@protocol ARVirtualDisplay <NSObject>
- (instancetype)initWithDescriptor:(id<ARDisplayDescriptor>)descriptor;
- (CGDirectDisplayID)displayID;
- (BOOL)applySettings:(id<ARDisplaySettings>)settings;
@end
