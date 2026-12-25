import SwiftUI

/// Kotori 本体に寄せた配色（生成り・墨・葉緑・巣茶）。
/// Android 版 res/values/colors.xml と同じ値。
enum KotoriTheme {
    static let background = Color(red: 0.980, green: 0.965, blue: 0.933) // #FAF6EE 生成り
    static let card = Color(red: 1.000, green: 0.992, blue: 0.973) // #FFFDF8
    static let ink = Color(red: 0.180, green: 0.165, blue: 0.149) // #2E2A26 墨
    static let muted = Color(red: 0.478, green: 0.447, blue: 0.408) // #7A7268
    static let leaf = Color(red: 0.373, green: 0.478, blue: 0.369) // #5F7A5E 葉緑
    static let nest = Color(red: 0.651, green: 0.486, blue: 0.322) // #A67C52 巣茶
}
