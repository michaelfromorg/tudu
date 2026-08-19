// TODO(TASK-141): handle allocation failures
const std = @import("std");

pub fn main() void {
    // FIXME: free the allocator
    std.debug.print("hello", .{});
}
