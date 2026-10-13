/// Map a viewer client pixel to the source image using pixel centers.
/// The whole swapchain is stretched to the client; no implicit DPI conversion.
pub fn image_point(point: [i32; 2], client: [u32; 2], image: [u32; 2]) -> Option<[i32; 2]> {
    if client.contains(&0) || image.contains(&0) || image.iter().any(|n| *n > i32::MAX as u32) {
        return None;
    }
    let mut result = [0; 2];
    for axis in 0..2 {
        if point[axis] < 0 || point[axis] as u32 >= client[axis] {
            return None;
        }
        let center = 2 * point[axis] as u64 + 1;
        result[axis] = ((center * u64::from(image[axis])) / (2 * u64::from(client[axis]))) as i32;
    }
    Some(result)
}
