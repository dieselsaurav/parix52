//! Common functionality across pointing devices

use embassy_time::{Duration, Instant, Timer};
use embedded_hal::digital::InputPin;
use embedded_hal_async::digital::Wait;
use futures::future::pending;
use rmk_macro::{input_device, processor};
use rmk_types::keycode::HidKeyCode;

#[cfg(feature = "_ble")]
use crate::ble::sleep::report_activity;
use crate::channel::{send_hid_report, try_send_hid_report};
use crate::event::{
    Axis, AxisEvent, AxisValType, PointingEvent, PointingProcessorEvent, PointingSetCpiEvent, SleepStateEvent,
};
use crate::hid::{KeyboardReport, MouseReport, Report};
use crate::keymap::KeyMap;

pub const ALL_POINTING_DEVICES: u8 = 255;

// PARIX PATCH (2026-12-11): pointer speed from the keyboard, and a sniper
// key. Both act here, on the central, after the device's own axis settings
// and before the pointing mode: the pad's counts are scaled by a percentage
// the "pointer slower" / "pointer faster" keys (User16 / User17) step
// through and that is kept across power-offs; while the sniper key (User18)
// is held the result is divided again, for fine work. Fractions of a count
// are carried over, so slow movement is not lost.
const POINTER_SPEEDS: [u16; 9] = [40, 55, 70, 85, 100, 125, 150, 175, 200];
const POINTER_SPEED_DEFAULT: u8 = 4; // 100 %
/// The user-data slot the speed is kept in (0 = screen brightness, 1 = key light).
const POINTER_SLOT: u8 = 2;
static POINTER_LEVEL: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(POINTER_SPEED_DEFAULT);
static POINTER_LOADED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static SNIPER_HELD: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static SPEED_ACC_X: core::sync::atomic::AtomicI32 = core::sync::atomic::AtomicI32::new(0);
static SPEED_ACC_Y: core::sync::atomic::AtomicI32 = core::sync::atomic::AtomicI32::new(0);

// PARIX PATCH (2026-12-11): a pad's tap-then-hold drag. The device says when
// the left button goes down and comes up (`Axis::Button` 0x10 / 0x20, beside
// the click mask in its low bits); between the two it is held in every mouse
// report made here. If the device falls silent mid-drag (the half switched
// off, the link lost) the button is let go after `DRAG_SILENCE_MS`.
const BUTTON_DRAG_DOWN: u8 = 0x10;
const BUTTON_DRAG_UP: u8 = 0x20;

// PARIX PATCH (2026-12-11): a pad's other gestures, in the high byte of the
// same value (the IQS5xx driver's GESTURE_*): what each does on a Mac.
//   swipe left / right   forward / back in a browser or the Finder: Cmd+] / Cmd+[
//   swipe up / down      Mission Control / App Expose: Ctrl+Up / Ctrl+Down
//   zoom in / out        Cmd+= / Cmd+-
//   hold                 a right click
// "Left" is the pad's own X-: the processor's invert_x / invert_y / swap_xy,
// which say how the pad is mounted for the pointer, turn the swipes with it.
const HID_MINUS: u8 = 0x2D;
const HID_EQUAL: u8 = 0x2E;
const HID_LBRACKET: u8 = 0x2F;
const HID_RBRACKET: u8 = 0x30;
const HID_DOWN: u8 = 0x51;
const HID_UP: u8 = 0x52;
const MOD_LCTRL: u8 = 0x01;
const MOD_LGUI: u8 = 0x08;

/// A key with a modifier, pressed and let go.
async fn tap_combo(modifier: u8, key: u8) {
    for (modifier, key) in [(modifier, key), (0, 0)] {
        send_hid_report(Report::KeyboardReport(KeyboardReport {
            modifier,
            reserved: 0,
            leds: 0,
            keycodes: [key, 0, 0, 0, 0, 0],
        }))
        .await;
        Timer::after_millis(10).await;
    }
}
const DRAG_SILENCE_MS: u32 = 1500;
static DRAG_HELD: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static DRAG_LAST_MS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

// PARIX PATCH (2026-12-11): the pointer moves as it does under the Mac's own
// trackpad. Kumar: "can we make as close to the mac?"; of a first version
// with a second curve and a key to switch, "no dont do that jugglery just
// implement the mac"; and of having to switch macOS's mouse acceleration
// off for it, "i dont want to touch the accelartion, can you find a soln".
//
// The keyboard reaches the Mac as a mouse, and macOS accelerates every mouse
// with its own curve M. What is wanted is the trackpad's curve T. So the
// counts sent are the ones macOS's M turns into T's result: for a finger
// speed x, the mouse speed M^-1(k T(x)), k being the speed keys' factor --
// T scaled BEFORE the inversion, so the keys change the speed and not the
// shape. At 100 % the pointer does what the built-in pad would.
//
// T is read off his MacBook (macOS 26.7.1): the built-in trackpad's
// `HIDAccelCurves` in the I/O registry, the entry for his tracking speed
// (`HIDPointerAcceleration` 45056 = 0.6875): gains 0.96 / 0.83 / 0.12,
// tangent speeds 7.1 and 18.0, in IOHIDFamily's parametric acceleration,
// speeds in inches a second:
//     f(x) = gl x + (gp x)^2 + (gc x)^3          up to the first tangent speed
//          = the tangent line from there          up to the second
//          = sqrt(a x + b), tangent to that line  beyond
// (the formula IS from memory of that source; the numbers it gives are
// sensible -- 92 points per inch of slow finger travel -- but it has not
// been checked against the source line by line.)
//
// M is MEASURED, on that Mac, over USB, with the Parix 42: the sweep on
// User19 (keyboard.rs) sends reports of 1..80 counts every 9 ms and
// scripts/ptrcal.swift records how far the pointer goes. A first version
// took M to be the generic HID mouse's parametric curve from
// IOHIDEventDriver's plist (0.96 / 1.06 / 0.18): macOS does not use that
// for this keyboard -- it accelerates far less through the middle -- and the
// table took off acceleration that was never there: "the 100% seem slow",
// "i cannot see the accelration working". Measured, 60 reports at each
// size, points per report by counts per report: 1: 0.20, 2: 0.41, 3: 0.90,
// 4: 1.90, 6: 3.90, 8: 5.90, 12: 9.91, 16: 13.91, 24: 21.92 -- one point
// more per count from 4 up, no acceleration at all there -- then 28: 29.2,
// 32: 39.0, 40: 58.6, 48: 78.2, 64: 117.4, 80: 144.2. (An earlier sweep with
// 4 to 10 reports at each size read the same: macOS has no run-up.)
// Between the measured sizes it is taken as straight.
//
// Tabulated: the gain x 1024 on one report's travel, by speed step and by
// that travel in counts. The Parix 42's table was for its TPS43 (818 counts
// per inch, a report every 9 ms). THIS table is for the Parix 52's Cirque
// pad (2026-12-20) and is NOT MEASURED: the same T and the same M, made
// for 340 counts per inch and a report every 10 ms. 340 is from the
// datasheet's active range (X 128..1920, Y 64..1472 across 40 mm: 1138
// and 894 counts per inch) over `cursor_divisor = 3`, the two axes
// averaged; the pad's curved overlay may make the true figure another.
// If 100 % does not feel like the Mac's own pad, the figure to change is
// CPI in the Python in vendor/rmk/PATCH.md. Change `cursor_divisor`,
// either tracking speed in macOS, the Mac, or go from USB to Bluetooth
// (macOS judges a mouse's speed by when its reports arrive), and it wants
// making again.
const MAC_GAIN: [[u16; 160]; 9] = [
    [
        662, 662, 777, 770, 719, 660, 611, 584, 569, 563, 562, 567, 574, 584, 596, 610,
        625, 641, 658, 675, 694, 713, 732, 752, 772, 792, 811, 828, 844, 853, 848, 843,
        839, 834, 830, 825, 816, 808, 801, 793, 787, 780, 774, 768, 762, 757, 752, 747,
        742, 737, 733, 729, 725, 721, 717, 714, 710, 707, 704, 701, 698, 695, 692, 689,
        686, 683, 680, 677, 673, 670, 667, 664, 661, 658, 655, 652, 648, 645, 642, 639,
        636, 633, 630, 627, 624, 621, 618, 615, 612, 610, 607, 604, 601, 598, 596, 593,
        590, 588, 585, 583, 580, 578, 575, 573, 570, 568, 565, 563, 560, 558, 556, 554,
        551, 549, 547, 545, 542, 540, 538, 536, 534, 532, 530, 528, 526, 524, 523, 522,
        521, 520, 519, 518, 517, 516, 515, 514, 513, 512, 511, 510, 509, 508, 507, 506,
        505, 504, 503, 502, 501, 500, 499, 498, 497, 496, 496, 495, 494, 493, 492, 491,
    ],
    [
        911, 911, 1042, 909, 821, 745, 706, 687, 681, 684, 692, 705, 722, 741, 762, 784,
        808, 833, 859, 886, 914, 942, 970, 999, 1026, 1024, 1021, 1019, 1017, 1008, 998, 989,
        980, 972, 965, 958, 951, 944, 938, 933, 927, 922, 917, 912, 908, 904, 899, 896,
        892, 888, 885, 881, 878, 875, 872, 869, 866, 864, 861, 859, 856, 854, 852, 849,
        847, 844, 841, 838, 835, 832, 829, 826, 823, 820, 817, 814, 810, 807, 804, 801,
        797, 794, 791, 788, 787, 786, 786, 785, 785, 784, 783, 782, 782, 781, 780, 779,
        778, 777, 775, 774, 773, 772, 771, 769, 768, 767, 766, 764, 763, 761, 760, 759,
        757, 756, 755, 753, 752, 750, 749, 747, 746, 744, 743, 741, 740, 739, 737, 736,
        734, 733, 731, 730, 728, 727, 725, 724, 722, 721, 719, 718, 717, 715, 714, 712,
        711, 709, 708, 706, 705, 704, 702, 701, 699, 698, 697, 695, 694, 692, 691, 690,
    ],
    [
        1159, 1159, 1163, 1036, 898, 831, 800, 790, 793, 805, 822, 844, 870, 897, 927, 959,
        992, 1026, 1061, 1097, 1133, 1170, 1167, 1166, 1167, 1163, 1153, 1144, 1136, 1128, 1121, 1114,
        1108, 1102, 1096, 1091, 1086, 1081, 1076, 1072, 1068, 1064, 1060, 1057, 1054, 1050, 1047, 1044,
        1042, 1039, 1036, 1034, 1031, 1029, 1027, 1025, 1023, 1021, 1019, 1017, 1015, 1013, 1012, 1010,
        1007, 1005, 1007, 1010, 1013, 1015, 1017, 1019, 1020, 1021, 1022, 1023, 1023, 1024, 1024, 1024,
        1023, 1023, 1023, 1022, 1022, 1021, 1020, 1019, 1018, 1017, 1016, 1014, 1013, 1012, 1010, 1009,
        1007, 1006, 1004, 1003, 1001, 999, 998, 996, 994, 992, 990, 989, 987, 985, 983, 981,
        979, 977, 975, 973, 971, 969, 967, 965, 963, 962, 960, 958, 956, 954, 952, 950,
        948, 946, 944, 942, 940, 938, 936, 934, 932, 930, 928, 926, 924, 922, 920, 918,
        916, 914, 913, 911, 909, 907, 905, 903, 901, 899, 898, 896, 894, 892, 890, 888,
    ],
    [
        1406, 1406, 1285, 1104, 975, 917, 895, 894, 905, 926, 952, 983, 1017, 1054, 1093, 1134,
        1176, 1219, 1263, 1301, 1297, 1296, 1297, 1287, 1278, 1271, 1265, 1259, 1253, 1248, 1244, 1239,
        1235, 1231, 1227, 1224, 1220, 1217, 1214, 1211, 1209, 1206, 1204, 1201, 1199, 1197, 1195, 1193,
        1191, 1189, 1188, 1186, 1185, 1183, 1182, 1180, 1183, 1190, 1198, 1205, 1212, 1218, 1224, 1230,
        1235, 1239, 1243, 1246, 1249, 1252, 1254, 1256, 1257, 1258, 1259, 1260, 1260, 1260, 1260, 1260,
        1260, 1259, 1258, 1257, 1256, 1255, 1254, 1253, 1251, 1250, 1248, 1247, 1245, 1243, 1241, 1239,
        1237, 1235, 1233, 1231, 1229, 1227, 1224, 1222, 1220, 1218, 1215, 1213, 1210, 1208, 1206, 1203,
        1201, 1198, 1196, 1193, 1191, 1189, 1186, 1184, 1181, 1179, 1176, 1174, 1171, 1169, 1166, 1164,
        1161, 1159, 1156, 1154, 1151, 1149, 1146, 1144, 1141, 1139, 1137, 1134, 1132, 1129, 1127, 1124,
        1122, 1120, 1117, 1115, 1113, 1110, 1108, 1106, 1103, 1101, 1099, 1096, 1094, 1092, 1089, 1087,
    ],
    [
        1653, 1653, 1406, 1172, 1051, 1002, 989, 997, 1018, 1047, 1082, 1122, 1165, 1211, 1259, 1309,
        1359, 1411, 1419, 1416, 1417, 1407, 1396, 1388, 1383, 1380, 1377, 1374, 1371, 1368, 1366, 1364,
        1362, 1360, 1358, 1357, 1355, 1353, 1352, 1351, 1349, 1348, 1347, 1346, 1345, 1344, 1343, 1342,
        1341, 1341, 1353, 1363, 1374, 1383, 1393, 1402, 1411, 1420, 1428, 1436, 1444, 1451, 1458, 1464,
        1470, 1475, 1479, 1483, 1486, 1489, 1491, 1493, 1494, 1495, 1496, 1497, 1497, 1497, 1497, 1496,
        1496, 1495, 1494, 1493, 1491, 1490, 1488, 1486, 1485, 1483, 1481, 1479, 1476, 1474, 1472, 1469,
        1467, 1464, 1462, 1459, 1457, 1454, 1451, 1449, 1446, 1443, 1440, 1437, 1434, 1431, 1428, 1426,
        1423, 1420, 1417, 1414, 1411, 1408, 1405, 1402, 1399, 1396, 1393, 1390, 1387, 1384, 1381, 1378,
        1375, 1372, 1369, 1366, 1363, 1360, 1357, 1354, 1351, 1348, 1345, 1342, 1339, 1336, 1333, 1331,
        1328, 1325, 1322, 1319, 1316, 1314, 1311, 1308, 1305, 1302, 1300, 1297, 1294, 1291, 1289, 1286,
    ],
    [
        2055, 2055, 1571, 1286, 1179, 1145, 1147, 1169, 1205, 1249, 1299, 1354, 1412, 1473, 1535, 1599,
        1607, 1603, 1601, 1584, 1571, 1563, 1558, 1556, 1557, 1560, 1562, 1565, 1567, 1569, 1571, 1572,
        1574, 1575, 1577, 1578, 1579, 1581, 1582, 1583, 1584, 1585, 1598, 1616, 1633, 1649, 1665, 1680,
        1695, 1709, 1722, 1735, 1747, 1759, 1770, 1781, 1792, 1802, 1812, 1821, 1831, 1840, 1848, 1855,
        1862, 1868, 1872, 1877, 1880, 1883, 1886, 1888, 1889, 1891, 1891, 1892, 1892, 1891, 1891, 1890,
        1889, 1888, 1886, 1884, 1883, 1881, 1878, 1876, 1874, 1871, 1868, 1865, 1863, 1860, 1856, 1853,
        1850, 1847, 1843, 1840, 1836, 1833, 1829, 1826, 1822, 1818, 1815, 1811, 1807, 1804, 1800, 1796,
        1792, 1788, 1785, 1781, 1777, 1773, 1769, 1765, 1761, 1758, 1754, 1750, 1746, 1742, 1738, 1734,
        1731, 1727, 1723, 1719, 1715, 1711, 1708, 1704, 1700, 1696, 1693, 1689, 1685, 1682, 1678, 1674,
        1671, 1667, 1663, 1660, 1656, 1652, 1649, 1645, 1642, 1638, 1635, 1631, 1628, 1624, 1621, 1617,
    ],
    [
        2227, 2227, 1670, 1399, 1307, 1288, 1304, 1342, 1392, 1450, 1516, 1585, 1658, 1734, 1786, 1777,
        1775, 1755, 1738, 1727, 1721, 1718, 1720, 1724, 1732, 1740, 1748, 1756, 1763, 1769, 1775, 1781,
        1786, 1791, 1795, 1800, 1804, 1825, 1852, 1877, 1902, 1925, 1947, 1968, 1988, 2007, 2025, 2043,
        2060, 2076, 2091, 2106, 2120, 2134, 2147, 2160, 2172, 2184, 2196, 2207, 2218, 2228, 2238, 2246,
        2254, 2260, 2266, 2271, 2275, 2278, 2281, 2283, 2285, 2286, 2286, 2287, 2286, 2286, 2285, 2284,
        2282, 2281, 2279, 2276, 2274, 2271, 2269, 2266, 2262, 2259, 2256, 2252, 2249, 2245, 2241, 2237,
        2233, 2229, 2225, 2221, 2216, 2212, 2207, 2203, 2199, 2194, 2190, 2185, 2180, 2176, 2171, 2166,
        2162, 2157, 2152, 2148, 2143, 2138, 2134, 2129, 2124, 2119, 2115, 2110, 2105, 2100, 2096, 2091,
        2086, 2082, 2077, 2072, 2068, 2063, 2059, 2054, 2049, 2045, 2040, 2036, 2031, 2027, 2022, 2018,
        2013, 2009, 2004, 2000, 1996, 1991, 1987, 1983, 1978, 1974, 1970, 1965, 1961, 1957, 1953, 1949,
    ],
    [
        2400, 2400, 1769, 1512, 1435, 1430, 1462, 1514, 1579, 1652, 1732, 1817, 1905, 1948, 1937, 1930,
        1904, 1887, 1876, 1871, 1870, 1874, 1882, 1893, 1906, 1921, 1934, 1947, 1959, 1969, 1980, 1989,
        1998, 2016, 2054, 2090, 2125, 2157, 2188, 2217, 2245, 2271, 2296, 2320, 2343, 2365, 2385, 2405,
        2425, 2443, 2461, 2477, 2494, 2509, 2525, 2539, 2553, 2567, 2580, 2592, 2604, 2616, 2627, 2637,
        2646, 2653, 2659, 2665, 2669, 2673, 2676, 2678, 2680, 2681, 2682, 2682, 2681, 2680, 2679, 2678,
        2676, 2674, 2671, 2668, 2665, 2662, 2659, 2655, 2651, 2647, 2643, 2639, 2635, 2630, 2626, 2621,
        2616, 2611, 2606, 2601, 2596, 2591, 2586, 2580, 2575, 2570, 2564, 2559, 2553, 2548, 2542, 2537,
        2531, 2526, 2520, 2515, 2509, 2503, 2498, 2492, 2487, 2481, 2476, 2470, 2464, 2459, 2453, 2448,
        2442, 2437, 2431, 2426, 2420, 2415, 2409, 2404, 2399, 2393, 2388, 2382, 2377, 2372, 2367, 2361,
        2356, 2351, 2346, 2340, 2335, 2330, 2325, 2320, 2315, 2310, 2305, 2300, 2295, 2290, 2285, 2280,
    ],
    [
        2572, 2572, 1868, 1625, 1563, 1573, 1619, 1686, 1766, 1854, 1949, 2048, 2104, 2091, 2078, 2049,
        2029, 2018, 2013, 2014, 2020, 2030, 2044, 2061, 2081, 2101, 2120, 2138, 2154, 2170, 2184, 2236,
        2285, 2331, 2374, 2415, 2453, 2489, 2524, 2557, 2588, 2617, 2645, 2672, 2698, 2722, 2746, 2768,
        2790, 2810, 2830, 2849, 2867, 2885, 2902, 2918, 2934, 2949, 2964, 2978, 2991, 3005, 3017, 3028,
        3037, 3046, 3053, 3059, 3064, 3068, 3071, 3073, 3075, 3076, 3077, 3077, 3076, 3075, 3073, 3071,
        3069, 3067, 3064, 3060, 3057, 3053, 3049, 3045, 3040, 3036, 3031, 3026, 3021, 3015, 3010, 3005,
        2999, 2993, 2988, 2982, 2976, 2970, 2964, 2958, 2951, 2945, 2939, 2933, 2926, 2920, 2914, 2907,
        2901, 2895, 2888, 2882, 2875, 2869, 2862, 2856, 2849, 2843, 2837, 2830, 2824, 2817, 2811, 2805,
        2798, 2792, 2785, 2779, 2773, 2767, 2760, 2754, 2748, 2742, 2735, 2729, 2723, 2717, 2711, 2705,
        2699, 2693, 2687, 2681, 2675, 2669, 2663, 2657, 2651, 2646, 2640, 2634, 2628, 2623, 2617, 2611,
    ],
];
/// Integer square root (floor).
fn isqrt(v: u32) -> u32 {
    if v < 2 {
        return v;
    }
    let mut x = v;
    let mut y = (x + 1) / 2;
    while y < x {
        x = y;
        y = (x + v / x) / 2;
    }
    x
}


/// One step slower (`faster == false`) or faster, stopping at either end,
/// and remembered. The pointer speed keys call this.
pub(crate) async fn step_pointer_speed(faster: bool) {
    use core::sync::atomic::Ordering::Relaxed;
    let old = POINTER_LEVEL.load(Relaxed).min(POINTER_SPEEDS.len() as u8 - 1);
    let new = if faster {
        (old + 1).min(POINTER_SPEEDS.len() as u8 - 1)
    } else {
        old.saturating_sub(1)
    };
    if new == old {
        return;
    }
    POINTER_LEVEL.store(new, Relaxed);
    #[cfg(feature = "split")]
    crate::panel::changed();
    #[cfg(feature = "storage")]
    crate::storage::store_user_data(POINTER_SLOT, &[new]).await.ok();
}

/// The pointer speed chosen with the speed keys, in percent (for a status
/// screen).
pub fn pointer_speed_percent() -> u16 {
    let level = POINTER_LEVEL.load(core::sync::atomic::Ordering::Relaxed);
    POINTER_SPEEDS[(level as usize).min(POINTER_SPEEDS.len() - 1)]
}

/// The sniper key is held (for a status screen).
pub fn sniper_held() -> bool {
    SNIPER_HELD.load(core::sync::atomic::Ordering::Relaxed)
}

/// The sniper key went down or came up.
pub(crate) fn set_sniper(held: bool) {
    if SNIPER_HELD.swap(held, core::sync::atomic::Ordering::Relaxed) != held {
        #[cfg(feature = "split")]
        crate::panel::changed();
    }
}

/// ...as the central reports it, on a peripheral with the status screen.
#[cfg(feature = "split")]
pub(crate) fn set_sniper_quiet(held: bool) {
    SNIPER_HELD.store(held, core::sync::atomic::Ordering::Relaxed);
}

/// The speed step, for the split link (panel.rs).
#[cfg(feature = "split")]
pub(crate) fn pointer_level() -> u8 {
    POINTER_LEVEL.load(core::sync::atomic::Ordering::Relaxed)
}

#[cfg(feature = "split")]
pub(crate) fn set_pointer_level(level: u8) {
    POINTER_LEVEL.store(level.min(POINTER_SPEEDS.len() as u8 - 1), core::sync::atomic::Ordering::Relaxed);
}

/// Scale one event's X and Y by the chosen speed (and the sniper), carrying
/// the remainders.
fn scale_pointer(x: i16, y: i16) -> (i16, i16) {
    use core::sync::atomic::Ordering::Relaxed;
    let level = POINTER_LEVEL.load(Relaxed).min(POINTER_SPEEDS.len() as u8 - 1);
    let sniper = SNIPER_HELD.load(Relaxed);
    // The Mac's curve: gain x 1024 by this report's travel. Under the
    // sniper, a third of its slowest gain, whatever the finger's speed.
    let travel = isqrt((i32::from(x) * i32::from(x) + i32::from(y) * i32::from(y)) as u32) as usize;
    let row = &MAC_GAIN[level as usize];
    let gain = if sniper { i32::from(row[1]) / 3 } else { i32::from(row[travel.min(row.len() - 1)]) };
    // (the speed step is in the table: the row)
    let (num, den) = (gain, 1024);
    let one = |acc: &core::sync::atomic::AtomicI32, v: i16| {
        let total = acc.load(Relaxed) + i32::from(v) * num;
        let out = total / den;
        acc.store(total - out * den, Relaxed);
        out.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16
    };
    (one(&SPEED_ACC_X, x), one(&SPEED_ACC_Y, y))
}

/// Motion data from the sensor
#[derive(Debug, Clone, Copy, Default)]
pub struct MotionData {
    pub dx: i16,
    pub dy: i16,
}

/// Errors of pointing devices
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum PointingDriverError {
    /// SPI communication error
    Spi,
    /// Invalid product ID detected
    InvalidProductId(u8),
    /// Initialization failed
    InitFailed,
    /// Invalid CPI value
    InvalidCpi,
    /// Invalid firmware signature detected
    InvalidFwSignature((u8, u8)),
    /// Invalid rotational transform angle
    InvalidRotTransAngle,
    /// Not implemented
    NotImplementedError,
}

pub trait PointingDriver {
    type MOTION: InputPin + Wait;

    async fn init(&mut self) -> Result<(), PointingDriverError>;
    async fn read_motion(&mut self) -> Result<MotionData, PointingDriverError>;
    fn motion_pending(&mut self) -> bool;
    fn motion_gpio(&mut self) -> Option<&mut Self::MOTION>;
    /// Wheel ticks produced since the last call (positive = scroll up), for
    /// drivers that derive scrolling themselves, e.g. a trackpad's scroll ring.
    fn take_wheel(&mut self) -> i16 {
        0
    }
    /// Mouse buttons to click once (bit 0 = left), for drivers that detect
    /// taps themselves.
    fn take_clicks(&mut self) -> u8 {
        0
    }
    async fn set_resolution(&mut self, _cpi: u16) -> Result<(), PointingDriverError> {
        debug!("set_resolution() is not implemented for this sensor.");
        Err(PointingDriverError::NotImplementedError)
    }
    /// Set low-power mode.
    /// A pointing driver which has low-power mode should re-implement this function.
    /// This function is called when the keyboard goes idle(sleep).
    async fn set_low_power(&mut self, _enabled: bool) -> Result<(), PointingDriverError> {
        Ok(())
    }
}

/// Initialization state for the device
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InitState {
    Pending,
    Initializing(u8),
    Ready,
    Failed,
}

/// PointingDevice an InputDevice for RMK
///
/// This device publishes `PointingEvent` events with relative X/Y movement.
#[processor(subscribe = [PointingSetCpiEvent, SleepStateEvent])]
#[input_device(publish = PointingEvent)]
pub struct PointingDevice<S: PointingDriver> {
    pub sensor: S,
    pub init_state: InitState,
    pub poll_interval: Duration,
    pub id: u8,
    pub report_interval: Duration,
    pub last_poll: Instant,
    pub last_report: Instant,
    pub accumulated_x: i32,
    pub accumulated_y: i32,
    pub accumulated_wheel: i32,
    pub accumulated_clicks: u8,
}

impl<S: PointingDriver> PointingDevice<S> {
    const MAX_INIT_RETRIES: u8 = 3;

    async fn try_init(&mut self) -> bool {
        match self.init_state {
            InitState::Ready => return true,
            InitState::Failed => return false,
            InitState::Pending => {
                self.init_state = InitState::Initializing(0);
            }
            InitState::Initializing(_) => {}
        }

        if let InitState::Initializing(retry_count) = self.init_state {
            info!(
                "PointingDevice {}: Initializing sensor (attempt {})",
                self.id,
                retry_count + 1
            );

            match self.sensor.init().await {
                Ok(()) => {
                    info!("PointingDevice {}: Sensor initialized successfully", self.id);
                    self.init_state = InitState::Ready;
                    return true;
                }
                Err(e) => {
                    error!("PointingDevice {}: Init failed: {:?}", self.id, e);
                    if retry_count + 1 >= Self::MAX_INIT_RETRIES {
                        error!("PointingDevice {}: Max retries reached, giving up", self.id);
                        self.init_state = InitState::Failed;
                        return false;
                    }
                    self.init_state = InitState::Initializing(retry_count + 1);
                    Timer::after(Duration::from_millis(100)).await;
                    return false;
                }
            }
        }

        false
    }

    async fn poll_once(&mut self) {
        if !self.sensor.motion_pending() {
            return;
        }

        match self.sensor.read_motion().await {
            Ok(motion) => {
                self.accumulated_x = self.accumulated_x.saturating_add(motion.dx as i32);
                self.accumulated_y = self.accumulated_y.saturating_add(motion.dy as i32);
                self.accumulated_wheel = self.accumulated_wheel.saturating_add(self.sensor.take_wheel() as i32);
                self.accumulated_clicks |= self.sensor.take_clicks();
            }
            Err(_e) => {
                warn!("PointingDevice {}: Read motion error", self.id);
            }
        }
    }

    fn take_report_event(&mut self) -> Option<PointingEvent> {
        if self.accumulated_x == 0 && self.accumulated_y == 0 && self.accumulated_wheel == 0 && self.accumulated_clicks == 0
        {
            return None;
        }

        // A click travels alone, in the third slot; motion and wheel that came
        // with it wait for the next report.
        if self.accumulated_clicks != 0 {
            let clicks = core::mem::take(&mut self.accumulated_clicks);
            let zero = |axis| AxisEvent {
                typ: AxisValType::Rel,
                axis,
                value: 0,
            };
            return Some(PointingEvent {
                device_id: self.id,
                axes: [
                    zero(Axis::X),
                    zero(Axis::Y),
                    AxisEvent {
                        typ: AxisValType::Rel,
                        axis: Axis::Button,
                        value: clicks as i16,
                    },
                ],
            });
        }

        let dx = self.accumulated_x.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        let dy = self.accumulated_y.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        let dz = self.accumulated_wheel.clamp(i16::MIN as i32, i16::MAX as i32) as i16;

        self.accumulated_x = 0;
        self.accumulated_y = 0;
        self.accumulated_wheel = 0;

        Some(PointingEvent {
            device_id: self.id,
            axes: [
                AxisEvent {
                    typ: AxisValType::Rel,
                    axis: Axis::X,
                    value: dx,
                },
                AxisEvent {
                    typ: AxisValType::Rel,
                    axis: Axis::Y,
                    value: dy,
                },
                AxisEvent {
                    typ: AxisValType::Rel,
                    axis: Axis::Z,
                    value: dz,
                },
            ],
        })
    }
}

impl<S: PointingDriver> PointingDevice<S> {
    async fn on_pointing_set_cpi_event(&mut self, e: PointingSetCpiEvent) {
        if e.device_id == self.id {
            info!("PointingDevice {}: Setting resolution to {}", self.id, e.cpi);
            if let Err(err) = self.sensor.set_resolution(e.cpi).await {
                debug!("PointingDevice {}: Setting resolution failed: {:?}", self.id, err);
            }
        }
    }

    async fn on_sleep_state_event(&mut self, e: SleepStateEvent) {
        // Before init the sensor has no registers to update; init applies the
        // awake state itself.
        if self.init_state != InitState::Ready {
            return;
        }
        if let Err(err) = self.sensor.set_low_power(e.0).await {
            debug!("PointingDevice {}: low power switch failed: {:?}", self.id, err);
        }
    }

    // Read accumulated pointing event
    //
    // +--------------- loop ---------------+
    // ¦ poll_wait   report_wait            ¦
    // ¦     ¦           ¦                  ¦
    // ¦     V           V                  ¦
    // ¦ poll_once()     take_report_event()¦
    // ¦     ¦           ¦                  ¦
    // ¦     +- accum += ¦                  ¦
    // ¦                 >- Event returned  ¦
    // +------------------------------------+
    async fn read_pointing_event(&mut self) -> PointingEvent {
        use embassy_futures::select::{Either, select};

        while self.init_state != InitState::Ready {
            if !self.try_init().await && self.init_state == InitState::Failed {
                pending::<()>().await;
            }
        }

        if self.last_poll == Instant::MIN {
            self.last_poll = Instant::now();
        }
        if self.last_report == Instant::MIN {
            self.last_report = Instant::now();
        }

        loop {
            let poll_wait = async {
                if let Some(gpio) = self.sensor.motion_gpio() {
                    let _ = gpio.wait_for_low().await;
                } else {
                    Timer::after(
                        self.poll_interval
                            .checked_sub(self.last_poll.elapsed())
                            .unwrap_or(Duration::MIN),
                    )
                    .await;
                }
            };

            let report_wait = async {
                if self.accumulated_x != 0
                    || self.accumulated_y != 0
                    || self.accumulated_wheel != 0
                    || self.accumulated_clicks != 0
                {
                    Timer::after(
                        self.report_interval
                            .checked_sub(self.last_report.elapsed())
                            .unwrap_or(Duration::MIN),
                    )
                    .await;
                } else {
                    // Don't schedule report if there's no accumulated motion
                    pending::<()>().await;
                }
            };

            match select(poll_wait, report_wait).await {
                Either::First(_) => {
                    self.poll_once().await;
                    self.last_poll = Instant::now();
                }
                Either::Second(_) => {
                    if let Some(event) = self.take_report_event() {
                        self.last_report = Instant::now();
                        return event;
                    }
                }
            }
        }
    }
}

/// Pointing mode determines how raw XY motion is interpreted
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum PointingMode {
    /// Default cursor mode - XY maps to mouse XY movement
    Cursor(CursorConfig),
    /// Scroll mode - XY maps to wheel (vertical) and pan (horizontal)
    Scroll(ScrollConfig),
    /// Sniper mode - XY maps to cursor but at reduced sensitivity
    Sniper(SniperConfig),
    /// Caret mode, XY maps to vertical and horizontal caret movement
    Caret(CaretConfig),
}

impl Default for PointingMode {
    fn default() -> Self {
        Self::Cursor(CursorConfig::default())
    }
}

/// Configuration for cursor mode
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct CursorConfig {
    /// Multiplier for X axis. Higher = more output per unit of motion. 0 disables X.
    pub multiplier_x: u8,
    /// Multiplier for Y axis. Higher = more output per unit of motion. 0 disables Y.
    pub multiplier_y: u8,
    /// Invert X axis movement.
    pub invert_x: bool,
    /// Invert Y axis movement.
    pub invert_y: bool,
}

impl Default for CursorConfig {
    fn default() -> Self {
        Self {
            multiplier_x: 1,
            multiplier_y: 1,
            invert_x: false,
            invert_y: false,
        }
    }
}

/// Configuration for caret mode
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct CaretConfig {
    /// Disable X axis in caret mode.
    pub disable_x: bool,
    /// Disable y axis in caret mode.
    pub disable_y: bool,
    /// Invert X axis.
    pub invert_x: bool,
    /// Invert Y axis.
    pub invert_y: bool,
    /// Threshold for accumulated motion. Read this as sensitivity in caret mode.
    /// Higher values mean less sensitivity.
    pub threshold: i16,
    /// Keycode to emit for up rotation. Default: Up arrow
    pub keycode_up: HidKeyCode,
    /// Keycode to emit for down rotation. Default: Down arrow
    pub keycode_down: HidKeyCode,
    /// Keycode to emit for left rotation. Default: Left arrow
    pub keycode_left: HidKeyCode,
    /// Keycode to emit for right rotation. Default: Right arrow
    pub keycode_right: HidKeyCode,
}

impl Default for CaretConfig {
    fn default() -> Self {
        Self {
            disable_x: false,
            disable_y: false,
            invert_x: false,
            invert_y: false,
            threshold: 100,
            keycode_up: HidKeyCode::Up,
            keycode_down: HidKeyCode::Down,
            keycode_left: HidKeyCode::Left,
            keycode_right: HidKeyCode::Right,
        }
    }
}
/// Configuration for scroll mode
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct ScrollConfig {
    /// Multiplier for X axis (→ pan). Higher = more output per unit of motion. 0 disables horizontal pan.
    pub multiplier_x: u8,
    /// Divisor for X axis (→ pan). Higher = slower. 0 disables horizontal pan.
    pub divisor_x: u8,
    /// Multiplier for Y axis (→ wheel). Higher = more output per unit of motion. 0 disables vertical scroll.
    pub multiplier_y: u8,
    /// Divisor for Y axis (→ wheel). Higher = slower. 0 disables vertical scroll.
    pub divisor_y: u8,
    /// Invert X axis. In scroll mode X maps to pan, so this reverses pan direction.
    pub invert_x: bool,
    /// Invert Y axis. In scroll mode Y maps to wheel, so this reverses scroll direction.
    pub invert_y: bool,
}

impl Default for ScrollConfig {
    fn default() -> Self {
        Self {
            multiplier_x: 1,
            multiplier_y: 1,
            divisor_x: 8,
            divisor_y: 8,
            invert_x: false,
            invert_y: false,
        }
    }
}
/// Configuration for sniper (precision) mode
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct SniperConfig {
    /// Multiplier for both axes. Higher = more output per unit of motion.
    pub multiplier: u8,
    /// Divisor for both axes. Higher = slower, more precise movement.
    pub divisor: u8,
    /// Invert X axis movement.
    pub invert_x: bool,
    /// Invert Y axis movement.
    pub invert_y: bool,
}

impl Default for SniperConfig {
    fn default() -> Self {
        Self {
            multiplier: 1,
            divisor: 4,
            invert_x: false,
            invert_y: false,
        }
    }
}

/// Accumulator for sub-unit motion deltas (used in Scroll and Sniper modes)
///
/// When dividing motion by a divisor, small movements would be lost.
/// The accumulator keeps track of the remainder so sub-unit deltas
/// accumulate until they produce a non-zero output.
#[derive(Clone, Debug, Default)]
pub struct MotionAccumulator {
    remainder_x: i16,
    remainder_y: i16,
}

impl MotionAccumulator {
    /// Reset accumulator (call when mode changes)
    pub fn reset(&mut self) {
        self.reset_x();
        self.reset_y();
    }

    /// Reset x axis remainder of accumulator
    pub fn reset_x(&mut self) {
        self.remainder_x = 0;
    }

    /// Reset y axis remainder of accumulator
    pub fn reset_y(&mut self) {
        self.remainder_y = 0;
    }

    /// Accumulate motion and return the divided output, keeping remainder.
    /// A divisor of 0 disables that axis (always outputs 0).
    pub fn accumulate(&mut self, dx: i16, dy: i16, ratio_x: (u8, u8), ratio_y: (u8, u8)) -> (i16, i16) {
        let out_x = if ratio_x.1 == 0 {
            self.remainder_x = 0;
            0
        } else {
            let total_x = self.remainder_x.saturating_add(dx * ratio_x.0 as i16);
            let out = total_x / ratio_x.1 as i16;
            self.remainder_x = total_x - out * ratio_x.1 as i16;
            out
        };

        let out_y = if ratio_y.1 == 0 {
            self.remainder_y = 0;
            0
        } else {
            let total_y = self.remainder_y.saturating_add(dy * ratio_y.0 as i16);
            let out = total_y / ratio_y.1 as i16;
            self.remainder_y = total_y - out * ratio_y.1 as i16;
            out
        };

        (out_x, out_y)
    }

    /// Accumulate motion and return the divided output, keeping remainder.
    /// Do not subtract output from remainder.
    pub fn accumulate_persistent(&mut self, dx: i16, dy: i16, ratio_x: (u8, u8), ratio_y: (u8, u8)) -> (i16, i16) {
        let out_x = if ratio_x.1 == 0 {
            self.remainder_x = 0;
            0
        } else {
            let total_x = self.remainder_x.saturating_add(dx * ratio_x.0 as i16);
            let out = total_x / ratio_x.1 as i16;
            self.remainder_x = total_x;
            out
        };

        let out_y = if ratio_y.1 == 0 {
            self.remainder_y = 0;
            0
        } else {
            let total_y = self.remainder_y.saturating_add(dy * ratio_y.0 as i16);
            let out = total_y / ratio_y.1 as i16;
            self.remainder_y = total_y;
            out
        };

        (out_x, out_y)
    }
}

#[derive(Clone)]
pub struct PointingProcessorConfig {
    /// The id of the PointingDevice this processor handles.
    /// Use ALL_POINTING_DEVICES (255) to process events from all devices.
    pub device_id: u8,
    /// Invert X axis (applied to all modes before mode-specific processing)
    pub invert_x: bool,
    /// Invert Y axis (applied to all modes before mode-specific processing)
    pub invert_y: bool,
    /// Swap X and Y axes (applied to all modes before mode-specific processing)
    pub swap_xy: bool,
    /// Layer to hold active while the pointer moves, so the keys near the
    /// pad become mouse buttons; released `auto_layer_timeout` after the
    /// last motion. `None` disables it.
    pub auto_layer: Option<u8>,
    /// How long the auto layer stays on after the last motion.
    pub auto_layer_timeout: Duration,
}

impl Default for PointingProcessorConfig {
    fn default() -> Self {
        Self {
            device_id: ALL_POINTING_DEVICES,
            invert_x: false,
            invert_y: false,
            swap_xy: false,
            auto_layer: None,
            auto_layer_timeout: Duration::from_millis(650),
        }
    }
}

/// PointingProcessor that converts motion events to mouse reports
#[processor(subscribe = [PointingEvent, PointingProcessorEvent], poll_interval = 50)]
pub struct PointingProcessor<'a> {
    /// Reference to the keymap (used for mouse_buttons)
    keymap: &'a KeyMap<'a>,
    config: PointingProcessorConfig,
    /// Motion accumulator for scroll/sniper modes
    accumulator: MotionAccumulator,
    /// current active mode
    current_mode: PointingMode,
    /// The auto layer is on, and when it should go off if no motion comes.
    auto_layer_until: Option<Instant>,
    /// PARIX PATCH: pointer travel held back while the host link was busy
    /// (2026-12-18, Kumar: "some time i feel lag on the cursor"). Movement
    /// went into the report queue, 16 deep, one report per pad reading: when
    /// the link to the host fell behind (Bluetooth, sharing the radio with
    /// the other half) the queue filled, and the pointer then ran up to 16
    /// readings -- a fifth of a second -- behind the finger, and lost what
    /// came after. Now a reading that finds a report still waiting is added
    /// up here instead and goes out with the next one that finds the queue
    /// empty, or from `poll` once the finger has stopped: at most one
    /// movement report waits, and none is lost.
    carry: (i32, i32),
}

impl<'a> PointingProcessor<'a> {
    /// Create a new pointing processor with default settings
    pub fn new(keymap: &'a KeyMap<'a>, config: PointingProcessorConfig) -> Self {
        Self {
            keymap,
            config,
            accumulator: MotionAccumulator::default(),
            current_mode: PointingMode::default(),
            auto_layer_until: None,
            carry: (0, 0),
        }
    }

    /// Motion seen: hold the auto layer on and push its deadline.
    fn touch_auto_layer(&mut self) {
        if let Some(layer) = self.config.auto_layer {
            self.keymap.set_auto_layer(Some(layer));
            self.auto_layer_until = Some(Instant::now() + self.config.auto_layer_timeout);
        }
    }

    /// Send the travel in `carry`, unless a report is still waiting.
    fn flush_carry(&mut self, buttons: u8) {
        if self.carry == (0, 0) || crate::channel::report_queue_busy() {
            return;
        }
        let x = self.carry.0.clamp(-32767, 32767);
        let y = self.carry.1.clamp(-32767, 32767);
        self.carry = (self.carry.0 - x, self.carry.1 - y);
        try_send_hid_report(Report::MouseReport(MouseReport {
            buttons,
            x: x as i16,
            y: y as i16,
            wheel: 0,
            pan: 0,
        }));
    }

    /// Every 50 ms: drop the auto layer once its deadline has passed. A key
    /// pressed on it and still held is safe: releases resolve against the
    /// layer the press was made on.
    async fn poll(&mut self) {
        // PARIX PATCH: the speed the keys last left, read once. The store
        // answers only after its task has started: a read that times out is
        // tried again on the next poll.
        #[cfg(feature = "storage")]
        if !POINTER_LOADED.load(core::sync::atomic::Ordering::Relaxed) {
            if let Ok(stored) = embassy_time::with_timeout(
                Duration::from_millis(250),
                crate::storage::read_user_data(POINTER_SLOT),
            )
            .await
            {
                if let Some(level) = stored.as_ref().and_then(|data| data.first()) {
                    POINTER_LEVEL.store(
                        (*level).min(POINTER_SPEEDS.len() as u8 - 1),
                        core::sync::atomic::Ordering::Relaxed,
                    );
                }
                POINTER_LOADED.store(true, core::sync::atomic::Ordering::Relaxed);
                #[cfg(feature = "split")]
                crate::panel::changed();
            }
        }
        // a drag whose device has gone quiet: let the button go
        if DRAG_HELD.load(core::sync::atomic::Ordering::Relaxed)
            && (Instant::now().as_millis() as u32)
                .wrapping_sub(DRAG_LAST_MS.load(core::sync::atomic::Ordering::Relaxed))
                > DRAG_SILENCE_MS
        {
            DRAG_HELD.store(false, core::sync::atomic::Ordering::Relaxed);
            try_send_hid_report(Report::MouseReport(MouseReport {
                buttons: self.keymap.mouse_buttons(),
                x: 0,
                y: 0,
                wheel: 0,
                pan: 0,
            }));
        }
        // (what a busy link held back, once the finger has stopped)
        self.flush_carry(
            self.keymap.mouse_buttons() | u8::from(DRAG_HELD.load(core::sync::atomic::Ordering::Relaxed)),
        );
        if let Some(until) = self.auto_layer_until
            && Instant::now() >= until
        {
            // PARIX PATCH (2026-12-23): not under a button that is down. The
            // layer is where the click keys are; it stays for as long as one
            // is held (a drag, or a press held while aiming) and for the
            // usual time after it is let go, which leaves room for a second
            // click.
            if self.keymap.mouse_buttons() != 0 || DRAG_HELD.load(core::sync::atomic::Ordering::Relaxed) {
                self.auto_layer_until = Some(Instant::now() + self.config.auto_layer_timeout);
            } else {
                self.keymap.set_auto_layer(None);
                self.auto_layer_until = None;
            }
        }
    }

    /// Set the pointing mode
    pub fn set_pointing_mode(&mut self, mode: PointingMode) -> &mut Self {
        self.current_mode = mode;
        self
    }

    // pointing events are generated by the PointingDevice after accumulating motion and applying the poll/report intervals.
    async fn on_pointing_event(&mut self, event: PointingEvent) {
        // Filter: only process events from the configured device
        if self.config.device_id != ALL_POINTING_DEVICES && event.device_id != self.config.device_id {
            return;
        }

        // Report activity for sleep management, as the keyboard does for key
        // events: on a pointing device, moving the ball is the activity.
        #[cfg(feature = "_ble")]
        report_activity();
        DRAG_LAST_MS.store(Instant::now().as_millis() as u32, core::sync::atomic::Ordering::Relaxed);

        let mut x = 0i16;
        let mut y = 0i16;
        let mut z = 0i16;
        let mut click = 0u8;
        let mut gesture = 0u8;
        let mut pan = 0i16;

        for axis_event in event.axes.iter() {
            match axis_event.axis {
                Axis::X => x = axis_event.value,
                Axis::Y => y = axis_event.value,
                Axis::Z => z = axis_event.value,
                Axis::H => pan = axis_event.value,
                Axis::Button => {
                    click = axis_event.value as u8;
                    gesture = (axis_event.value >> 8) as u8;
                }
                _ => {}
            }
        }

        // TEMPORARY (2026-12-14, the IQS5xx driver's GESTURE_DEBUG): the
        // pad's scroll flag, zoom flag and "two fingers down" as mouse
        // buttons 6, 7, 8, for a monitor on the host to read.
        if gesture & 0x40 != 0 {
            try_send_hid_report(Report::MouseReport(MouseReport {
                buttons: self.keymap.mouse_buttons() | (click & 0b111) << 5,
                x: 0,
                y: 0,
                wheel: 0,
                pan: 0,
            }));
            return;
        }

        // PARIX PATCH: a gesture the pad detected itself (see HID_* above).
        if gesture != 0 {
            self.touch_auto_layer();
            // the pad's X-, X+, Y+, Y- as left, right, down, up -- then
            // turned the way the pointer's axes are
            let (mut dx, mut dy) = match gesture {
                1 => (-1, 0),
                2 => (1, 0),
                3 => (0, 1),
                4 => (0, -1),
                _ => (0, 0),
            };
            if self.config.invert_x {
                dx = -dx;
            }
            if self.config.invert_y {
                dy = -dy;
            }
            if self.config.swap_xy {
                (dx, dy) = (dy, dx);
            }
            match (gesture, dx, dy) {
                (1..=4, -1, _) => tap_combo(MOD_LGUI, HID_RBRACKET).await,
                (1..=4, 1, _) => tap_combo(MOD_LGUI, HID_LBRACKET).await,
                (1..=4, _, -1) => tap_combo(MOD_LCTRL, HID_UP).await,
                (1..=4, _, 1) => tap_combo(MOD_LCTRL, HID_DOWN).await,
                (5, ..) => tap_combo(MOD_LGUI, HID_EQUAL).await,
                (6, ..) => tap_combo(MOD_LGUI, HID_MINUS).await,
                // a hold: a right click, by the tap's own path below
                (7, ..) => click |= 2,
                _ => {}
            }
            if click == 0 {
                return;
            }
        }

        // A tap on the pad: press and release, with whatever the keymap is
        // already holding. The release is queued, not tried, so a button can
        // never be left down.
        if click != 0 {
            self.touch_auto_layer();
            let held = self.keymap.mouse_buttons();
            let report = |buttons| {
                Report::MouseReport(MouseReport {
                    buttons,
                    x: 0,
                    y: 0,
                    wheel: 0,
                    pan: 0,
                })
            };
            // PARIX PATCH: a drag's button coming up, going down; then any
            // tap, with whatever is still held.
            if click & BUTTON_DRAG_UP != 0 {
                DRAG_HELD.store(false, core::sync::atomic::Ordering::Relaxed);
                send_hid_report(report(held)).await;
            }
            if click & BUTTON_DRAG_DOWN != 0 {
                DRAG_HELD.store(true, core::sync::atomic::Ordering::Relaxed);
                send_hid_report(report(held | 1)).await;
            }
            let tap = click & 0x0F;
            if tap != 0 {
                let drag = u8::from(DRAG_HELD.load(core::sync::atomic::Ordering::Relaxed));
                if click & BUTTON_DRAG_UP != 0 {
                    // the host needs to see the button up before it goes down again
                    Timer::after(Duration::from_millis(20)).await;
                }
                send_hid_report(report(held | drag | tap)).await;
                Timer::after(Duration::from_millis(20)).await;
                send_hid_report(report(held | drag)).await;
            }
            return;
        }

        if x != 0 || y != 0 || z != 0 || pan != 0 {
            self.touch_auto_layer();
        }

        // Z is a wheel the device computed itself (a trackpad's scroll ring).
        // It goes straight out as a wheel report, untouched by the modes.
        // (...and H a pan it computed, the same way.)
        if z != 0 || pan != 0 {
            // PARIX PATCH (2026-12-23): with the buttons that are down. This
            // said "none", which let go of a held click on the computer:
            // scrolling in the middle of a drag or a selection ended it.
            try_send_hid_report(Report::MouseReport(MouseReport {
                buttons: self.keymap.mouse_buttons()
                    | u8::from(DRAG_HELD.load(core::sync::atomic::Ordering::Relaxed)),
                x: 0,
                y: 0,
                wheel: z,
                pan,
            }));
        }
        if x == 0 && y == 0 {
            return;
        }

        // Apply global config transforms (before mode-specific processing).
        // Order: invert → swap → mode invert.
        // Mode-specific invert_x/y operate on the post-swap logical axes,
        // so if swap_xy is enabled, ScrollConfig::invert_y affects the physical X axis.
        if self.config.invert_x {
            x = -x;
        }
        if self.config.invert_y {
            y = -y;
        }
        if self.config.swap_xy {
            (x, y) = (y, x);
        }

        // PARIX PATCH: the speed keys' percentage, and the sniper.
        let (x, y) = scale_pointer(x, y);
        if x == 0 && y == 0 {
            return;
        }

        // (a drag's left button rides in every report while it is held)
        let buttons =
            self.keymap.mouse_buttons() | u8::from(DRAG_HELD.load(core::sync::atomic::Ordering::Relaxed));
        match self.current_mode {
            PointingMode::Cursor(_) | PointingMode::Scroll(_) | PointingMode::Sniper(_) => {
                // modes that generate mouse reports
                let mouse_report = match self.current_mode {
                    PointingMode::Cursor(cursor_config) => {
                        let out_x = x.saturating_mul(cursor_config.multiplier_x as i16);
                        let out_y = y.saturating_mul(cursor_config.multiplier_y as i16);
                        let out_x = if cursor_config.invert_x { -out_x } else { out_x };
                        let out_y = if cursor_config.invert_y { -out_y } else { out_y };
                        MouseReport {
                            buttons,
                            x: out_x,
                            y: out_y,
                            wheel: 0,
                            pan: 0,
                        }
                    }
                    PointingMode::Scroll(scroll_config) => {
                        let (sx, sy) = self.accumulator.accumulate(
                            x,
                            y,
                            (scroll_config.multiplier_x, scroll_config.divisor_x),
                            (scroll_config.multiplier_y, scroll_config.divisor_y),
                        );
                        if sx == 0 && sy == 0 {
                            return;
                        }
                        // Sensor X → pan, sensor Y → wheel.
                        // Default: sensor +Y produces negative wheel (scroll up in HID convention).
                        // invert_y reverses wheel direction; invert_x reverses pan direction.
                        let wheel = if scroll_config.invert_y { sy } else { -sy };
                        let pan = if scroll_config.invert_x { -sx } else { sx };
                        MouseReport {
                            buttons,
                            x: 0,
                            y: 0,
                            wheel,
                            pan,
                        }
                    }
                    PointingMode::Sniper(sniper_config) => {
                        let (sx, sy) = self.accumulator.accumulate(
                            x,
                            y,
                            (sniper_config.multiplier, sniper_config.divisor),
                            (sniper_config.multiplier, sniper_config.divisor),
                        );
                        if sx == 0 && sy == 0 {
                            return;
                        }
                        let out_x = if sniper_config.invert_x { -sx } else { sx };
                        let out_y = if sniper_config.invert_y { -sy } else { sy };
                        MouseReport {
                            buttons,
                            x: out_x,
                            y: out_y,
                            wheel: 0,
                            pan: 0,
                        }
                    }
                    _ => unreachable!(),
                };

                // Drop, never queue: the mouse shares the report queue with the
                // keyboard, and a pointer streaming at 100 Hz into a slow link
                // held every key release behind it until the OS auto-repeated.
                // A lost mouse delta is invisible; a late key release is not.
                if mouse_report.wheel == 0 && mouse_report.pan == 0 {
                    self.carry.0 += i32::from(mouse_report.x);
                    self.carry.1 += i32::from(mouse_report.y);
                    self.flush_carry(mouse_report.buttons);
                } else {
                    try_send_hid_report(Report::MouseReport(mouse_report));
                }
            }
            PointingMode::Caret(caret_config) => {
                if let Some((keycode, count)) = compute_caret_taps(x, y, &mut self.accumulator, &caret_config) {
                    for _ in 0..count {
                        tap_key(keycode).await;
                    }
                }
            }
        };
    }

    // pointing device events are used to change the mode (cursor/scroll/sniper) of the processor based on the device id. This allows users to trigger different modes if desired.
    pub async fn on_pointing_processor_event(&mut self, event: PointingProcessorEvent) {
        if self.config.device_id == ALL_POINTING_DEVICES || self.config.device_id == event.device_id {
            debug!(
                "PointingProcessor {}: setting mode to {:?}",
                self.config.device_id, event.mode
            );
            self.set_pointing_mode(event.mode);
        }
    }
}

/// Tap a key (press and release with a short delay) - used for caret mode
/// NOTE: This is a basic implementation because at the current state Keyboard (in keyboard.rs) does not support
/// sending in KeyActions from the processor layer. If that changes in the future, this can be updated to use KeyActions and support more complex behavior (e.g. modifiers, macros).
/// For the time being, this sends only simple key taps without modifiers.
async fn tap_key(keycode: HidKeyCode) {
    // Press
    send_hid_report(Report::KeyboardReport(KeyboardReport {
        modifier: 0,
        reserved: 0,
        leds: 0,
        keycodes: [keycode as u8, 0, 0, 0, 0, 0],
    }))
    .await;
    Timer::after_millis(5).await;
    // Release
    send_hid_report(Report::KeyboardReport(KeyboardReport {
        modifier: 0,
        reserved: 0,
        leds: 0,
        keycodes: [0, 0, 0, 0, 0, 0],
    }))
    .await;
    Timer::after_millis(5).await;
}

/// Pure function: given a (x, y) motion delta, decide whether caret mode
/// should fire key taps. Updates the accumulator in place (sign-change
/// aware via divisor logic, threshold-aligned, non-dominant reset).
/// Returns `(keycode, count)` if a tap should fire, `None` otherwise.
///
/// Caller is responsible for actually firing the taps (async).
fn compute_caret_taps(
    x: i16,
    y: i16,
    accumulator: &mut MotionAccumulator,
    cfg: &CaretConfig,
) -> Option<(HidKeyCode, u8)> {
    let divisor_x = if cfg.disable_x { 0 } else { 1 };
    let divisor_y = if cfg.disable_y { 0 } else { 1 };
    let (mut dx, mut dy) = accumulator.accumulate_persistent(x, y, (1, divisor_x), (1, divisor_y));

    if (dx.abs() + dy.abs()) <= cfg.threshold {
        return None;
    }

    enum MovementAxis {
        X,
        Y,
    }
    let axis = if dx.abs() >= dy.abs() {
        MovementAxis::X
    } else {
        MovementAxis::Y
    };

    let keycode = match axis {
        MovementAxis::X => match (dx > 0, cfg.invert_x) {
            (true, false) | (false, true) => cfg.keycode_right,
            (true, true) | (false, false) => cfg.keycode_left,
        },
        MovementAxis::Y => match (dy > 0, cfg.invert_y) {
            // default: +Y => down
            (true, false) | (false, true) => cfg.keycode_down,
            (true, true) | (false, false) => cfg.keycode_up,
        },
    };

    // Each tap reduces the running total on the dominant axis by `threshold`.
    // The number of iterations is the tap count.
    let mut count: u8 = 0;
    while (dx.abs() + dy.abs()) > cfg.threshold {
        let (reduce_x, reduce_y) = match axis {
            MovementAxis::X => {
                let r = if dx > 0 { -cfg.threshold } else { cfg.threshold };
                accumulator.reset_y(); //  non-dominant axis
                (r, 0)
            }
            MovementAxis::Y => {
                let r = if dy > 0 { -cfg.threshold } else { cfg.threshold };
                accumulator.reset_x(); //  non-dominant axis
                (0, r)
            }
        };
        (dx, dy) = accumulator.accumulate_persistent(reduce_x, reduce_y, (1, divisor_x), (1, divisor_y));
        count = count.saturating_add(1);
        if count == u8::MAX {
            break; // safety break to prevent infinite loop
        }
    }

    // Drop the non-dominant axis so stale samples cannot bleed in.
    match axis {
        MovementAxis::X => accumulator.reset_y(),
        MovementAxis::Y => accumulator.reset_x(),
    }

    if count == 0 { None } else { Some((keycode, count)) }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use embassy_time::Duration;
    use embedded_hal::digital::{ErrorType, InputPin};
    use embedded_hal_async::digital::Wait;

    use super::*;
    use crate::input_device::InputDevice;
    use crate::test_support::test_block_on as block_on;

    struct DummyDriver {
        pub motion_pending: bool,
        pub motion: MotionData,
        pub init_called: bool,
        pub fails_init: bool,
        pub motion_gpio: Option<DummyMotionPin>,
        pub read_called: bool,
    }

    impl PointingDriver for DummyDriver {
        type MOTION = DummyMotionPin;

        async fn init(&mut self) -> Result<(), PointingDriverError> {
            self.init_called = true;
            if self.fails_init {
                Err(PointingDriverError::InitFailed)
            } else {
                Ok(())
            }
        }

        async fn read_motion(&mut self) -> Result<MotionData, PointingDriverError> {
            self.read_called = true;
            Ok(self.motion)
        }

        fn motion_pending(&mut self) -> bool {
            self.motion_pending
        }

        fn motion_gpio(&mut self) -> Option<&mut Self::MOTION> {
            self.motion_gpio.as_mut()
        }
    }

    #[derive(Debug)]
    struct DummyError;

    struct DummyMotionPin {
        state: Cell<bool>, // true = High, false = Low
    }
    impl ErrorType for DummyMotionPin {
        type Error = DummyError;
    }
    impl embedded_hal::digital::Error for DummyError {
        fn kind(&self) -> embedded_hal::digital::ErrorKind {
            embedded_hal::digital::ErrorKind::Other
        }
    }

    impl DummyMotionPin {
        fn new() -> Self {
            Self { state: Cell::new(true) } // initial high, we wait for low
        }

        fn set_low(&self) {
            self.state.set(false);
        }

        fn set_high(&self) {
            self.state.set(true);
        }
    }

    impl InputPin for DummyMotionPin {
        fn is_high(&mut self) -> Result<bool, Self::Error> {
            Ok(self.state.get())
        }
        fn is_low(&mut self) -> Result<bool, Self::Error> {
            Ok(!self.state.get())
        }
    }

    impl Wait for DummyMotionPin {
        async fn wait_for_high(&mut self) -> Result<(), Self::Error> {
            while !self.state.get() { /* spin */ }
            Ok(())
        }

        async fn wait_for_low(&mut self) -> Result<(), Self::Error> {
            embassy_time::Timer::after(Duration::from_millis(500)).await;
            Ok(())
        }
        async fn wait_for_rising_edge(&mut self) -> Result<(), Self::Error> {
            todo!()
        }
        async fn wait_for_falling_edge(&mut self) -> Result<(), Self::Error> {
            todo!()
        }
        async fn wait_for_any_edge(&mut self) -> Result<(), Self::Error> {
            todo!()
        }
    }
    #[test]
    fn test_try_init_retries_and_fails() {
        let driver = DummyDriver {
            motion_pending: true,
            motion: MotionData { dx: 10, dy: -5 },
            init_called: false,
            fails_init: true,
            motion_gpio: None,
            read_called: false,
        };

        let mut device = PointingDevice {
            sensor: driver,
            init_state: InitState::Pending,
            poll_interval: Duration::from_millis(1),
            id: 1,

            report_interval: Duration::from_millis(1),
            last_poll: Instant::MIN,
            last_report: Instant::MIN,
            accumulated_x: 0,
            accumulated_y: 0,
            accumulated_wheel: 0,
            accumulated_clicks: 0,
        };

        let mut result = false;
        for i in 0..PointingDevice::<DummyDriver>::MAX_INIT_RETRIES {
            result = block_on(device.try_init());

            if i + 1 < PointingDevice::<DummyDriver>::MAX_INIT_RETRIES {
                // Vorletzte und erste Versuche: state sollte Initializing sein
                assert_eq!(device.init_state, InitState::Initializing(i + 1));
                assert!(!result, "Init should not succeed yet on attempt {}", i + 1);
            } else {
                // Letzter Versuch: state wird direkt auf Failed gesetzt
                assert_eq!(device.init_state, InitState::Failed);
                assert!(!result, "Init should fail after max retries");
            }
        }
        assert!(!result);
        assert_eq!(device.init_state, InitState::Failed);
    }

    #[test]
    fn test_try_init_sets_state() {
        let driver = DummyDriver {
            motion_pending: true,
            motion: MotionData { dx: 10, dy: -5 },
            init_called: false,
            fails_init: false,
            motion_gpio: None,
            read_called: false,
        };

        let mut device = PointingDevice {
            sensor: driver,
            init_state: InitState::Pending,
            poll_interval: Duration::from_millis(1),
            id: 1,

            report_interval: Duration::from_millis(1),
            last_poll: Instant::MIN,
            last_report: Instant::MIN,
            accumulated_x: 0,
            accumulated_y: 0,
            accumulated_wheel: 0,
            accumulated_clicks: 0,
        };

        // Run the async try_init
        let result = block_on(device.try_init());
        assert!(result, "Init should succeed");
        assert_eq!(device.init_state, InitState::Ready);
        assert!(device.sensor.init_called, "Driver init should be called");
    }

    #[test]
    fn test_poll_once_accumulate_motion() {
        let motion_pin = DummyMotionPin::new();

        let driver = DummyDriver {
            motion_pending: true,
            motion: MotionData { dx: 10, dy: -5 },
            init_called: false,
            fails_init: false,
            motion_gpio: Some(motion_pin),
            read_called: false,
        };

        let mut device = PointingDevice {
            sensor: driver,
            init_state: InitState::Pending,
            poll_interval: Duration::from_millis(1),
            id: 1,

            report_interval: Duration::from_millis(1),
            last_poll: Instant::MIN,
            last_report: Instant::MIN,
            accumulated_x: 0,
            accumulated_y: 0,
            accumulated_wheel: 0,
            accumulated_clicks: 0,
        };

        let inited = block_on(device.try_init());
        assert!(inited);
        assert_eq!(device.init_state, InitState::Ready);
        assert!(device.sensor.init_called);

        // poll_once should accumulate motion
        block_on(device.poll_once());
        assert_eq!(device.accumulated_x, 10);
        assert_eq!(device.accumulated_y, -5);
    }

    #[test]
    fn test_polling_without_motion_pin_generates_event() {
        let driver = DummyDriver {
            motion_pending: true,
            motion: MotionData { dx: 3, dy: -2 },
            read_called: false,
            init_called: true,
            fails_init: false,
            motion_gpio: None,
        };

        let mut device = PointingDevice {
            sensor: driver,
            init_state: InitState::Ready,
            poll_interval: Duration::from_millis(1),
            report_interval: Duration::from_millis(1),
            last_poll: Instant::MIN,
            last_report: Instant::MIN,
            accumulated_x: 0,
            accumulated_y: 0,
            accumulated_wheel: 0,
            accumulated_clicks: 0,
            id: 1,
        };

        let event = block_on(device.read_event());

        let axes = &event.axes;
        assert_eq!(axes[0].value, 3);
        assert_eq!(axes[1].value, -2);

        assert!(device.sensor.read_called);
    }

    #[test]
    fn test_polling_with_motion_pin_generates_event() {
        let motion_pin = DummyMotionPin::new();

        let driver = DummyDriver {
            motion_pending: true,
            motion: MotionData { dx: 10, dy: -5 },
            init_called: false,
            fails_init: false,
            motion_gpio: Some(motion_pin),
            read_called: false,
        };

        let mut device = PointingDevice {
            sensor: driver,
            init_state: InitState::Pending,
            poll_interval: Duration::from_millis(10000),
            id: 1,

            report_interval: Duration::from_millis(1),
            last_poll: Instant::MIN,
            last_report: Instant::MIN,
            accumulated_x: 0,
            accumulated_y: 0,
            accumulated_wheel: 0,
            accumulated_clicks: 0,
        };

        let start = Instant::now();
        let event = block_on(device.read_event());
        let duration = start.elapsed();

        let axes = &event.axes;
        assert_eq!(axes[0].value, 10);
        assert_eq!(axes[1].value, -5);
        // poll intervall is 10000 here, so if read_event took less than that, motion pin wait worked and we did not get the report form polling
        assert!(
            duration.as_millis() <= 1000,
            "read_event took too long: {}ms. Expected to be ~500ms due to motion pin triggering.",
            duration.as_millis()
        );

        assert!(device.sensor.read_called);
    }

    // === MotionAccumulator tests ===

    #[test]
    fn test_motion_accumulator_basic() {
        let mut acc = MotionAccumulator::default();

        // divisor=8: 3/8 = 0 remainder 3
        let (ox, oy) = acc.accumulate(3, 3, (1, 8), (1, 8));
        assert_eq!(ox, 0);
        assert_eq!(oy, 0);
        assert_eq!(acc.remainder_x, 3);
        assert_eq!(acc.remainder_y, 3);

        // 3+6=9, 9/8=1 remainder 1
        let (ox, oy) = acc.accumulate(6, 6, (1, 8), (1, 8));
        assert_eq!(ox, 1);
        assert_eq!(oy, 1);
        assert_eq!(acc.remainder_x, 1);
        assert_eq!(acc.remainder_y, 1);
    }

    #[test]
    fn test_motion_accumulator_negative() {
        let mut acc = MotionAccumulator::default();

        // Negative motion: -10/4 = -2 remainder -2
        let (ox, oy) = acc.accumulate(-10, -10, (1, 4), (1, 4));
        assert_eq!(ox, -2);
        assert_eq!(oy, -2);
        assert_eq!(acc.remainder_x, -2);
        assert_eq!(acc.remainder_y, -2);
    }

    #[test]
    fn test_motion_accumulator_reset() {
        let mut acc = MotionAccumulator::default();
        acc.accumulate(3, 5, (1, 8), (1, 8));
        assert_ne!(acc.remainder_x, 0);

        acc.reset();
        assert_eq!(acc.remainder_x, 0);
        assert_eq!(acc.remainder_y, 0);
    }

    #[test]
    fn test_motion_accumulator_zero_divisor_disables_axis() {
        let mut acc = MotionAccumulator::default();
        // divisor 0 should disable that axis (output 0)
        let (ox, oy) = acc.accumulate(5, -3, (1, 0), (1, 0));
        assert_eq!(ox, 0);
        assert_eq!(oy, 0);

        // One axis disabled, the other active
        let (ox, oy) = acc.accumulate(10, 10, (1, 0), (1, 2));
        assert_eq!(ox, 0); // X disabled
        assert_eq!(oy, 5); // 10/2 = 5

        // Remainder should not accumulate on disabled axis
        acc.reset();
        acc.accumulate(3, 3, (1, 0), (1, 8));
        acc.accumulate(3, 3, (1, 0), (1, 8));
        let (ox, oy) = acc.accumulate(3, 3, (1, 0), (1, 8));
        assert_eq!(ox, 0); // X always 0
        assert_eq!(oy, 1); // (3+3+3)/8 = 1 remainder 1
    }

    #[test]
    fn test_motion_accumulator_asymmetric_divisors() {
        let mut acc = MotionAccumulator::default();
        // Different divisors for x and y
        let (ox, oy) = acc.accumulate(10, 10, (1, 2), (1, 5));
        assert_eq!(ox, 5); // 10/2
        assert_eq!(oy, 2); // 10/5
    }

    #[test]
    fn test_motion_accumulator_persistent_keeps_total_in_remainder() {
        // accumulate_persistent does NOT subtract the output from the
        // remainder. The remainder is the full signed running total; the
        // output is just total / divisor. This is what caret mode needs:
        // the caller decides when to "spend" the remainder (via reset_x/y).
        let mut acc = MotionAccumulator::default();
        let (ox, oy) = acc.accumulate_persistent(150, 0, (1, 100), (1, 100));
        assert_eq!(ox, 1); // 150 / 100
        assert_eq!(oy, 0);
        assert_eq!(acc.remainder_x, 150); // total, NOT 50
        assert_eq!(acc.remainder_y, 0);

        // Second call: total_x = 150 + 50 = 200, out=2, remainder=200
        let (ox, oy) = acc.accumulate_persistent(50, 0, (1, 100), (1, 100));
        assert_eq!(ox, 2); // 200 / 100
        assert_eq!(oy, 0);
        assert_eq!(acc.remainder_x, 200);
        assert_eq!(acc.remainder_y, 0);
    }

    #[test]
    fn test_motion_accumulator_persistent_independent_axes() {
        // X and Y remainders are independent in accumulate_persistent:
        // movement on one axis never touches the other's running total.
        let mut acc = MotionAccumulator::default();
        let (ox, oy) = acc.accumulate_persistent(150, 0, (1, 100), (1, 100));
        assert_eq!(ox, 1);
        assert_eq!(oy, 0);
        assert_eq!(acc.remainder_x, 150);
        assert_eq!(acc.remainder_y, 0);

        // Now move purely on Y. X total is preserved (still 150), Y starts fresh.
        let (ox, oy) = acc.accumulate_persistent(0, 150, (1, 100), (1, 100));
        assert_eq!(ox, 1); // X total 150 / 100
        assert_eq!(oy, 1); // Y total 150 / 100
        assert_eq!(acc.remainder_x, 150);
        assert_eq!(acc.remainder_y, 150);
    }

    #[test]
    fn test_motion_accumulator_persistent_sub_threshold_accumulates() {
        // Several sub-threshold samples must build up the running total
        // in the remainder. The output (total / divisor) stays 0 until the
        // total crosses the threshold; then output jumps and remainder
        // continues to grow. Caret mode relies on the running total so
        // that slow deltas are not lost.
        let mut acc = MotionAccumulator::default();

        let (ox, oy) = acc.accumulate_persistent(30, 30, (1, 100), (1, 100));
        assert_eq!(ox, 0);
        assert_eq!(oy, 0);
        assert_eq!(acc.remainder_x, 30);
        assert_eq!(acc.remainder_y, 30);

        let (ox, oy) = acc.accumulate_persistent(30, 30, (1, 100), (1, 100));
        assert_eq!(ox, 0);
        assert_eq!(oy, 0);
        assert_eq!(acc.remainder_x, 60);
        assert_eq!(acc.remainder_y, 60);

        let (ox, oy) = acc.accumulate_persistent(30, 30, (1, 100), (1, 100));
        assert_eq!(ox, 0);
        assert_eq!(oy, 0);
        assert_eq!(acc.remainder_x, 90);
        assert_eq!(acc.remainder_y, 90);

        // Crosses threshold: total 90 + 20 = 110, out=1, remainder=110
        let (ox, oy) = acc.accumulate_persistent(20, 20, (1, 100), (1, 100));
        assert_eq!(ox, 1);
        assert_eq!(oy, 1);
        assert_eq!(acc.remainder_x, 110);
        assert_eq!(acc.remainder_y, 110);
    }

    #[test]
    fn test_motion_accumulator_persistent_sign_change_in_total() {
        // accumulate_persistent uses a signed running total. A counter-
        // direction sample just subtracts from the total. The caret
        // handler has to detect the sign change and reset that axis
        // (reset_x / reset_y) to avoid direction bias: otherwise
        // small counter-direction samples silently "use up" the running
        // total and block taps in the new direction.
        let mut acc = MotionAccumulator::default();
        acc.accumulate_persistent(80, 0, (1, 100), (1, 100));
        assert_eq!(acc.remainder_x, 80);

        // Counter-direction sample of 30: total = 80 - 30 = 50, no tap.
        let (ox, oy) = acc.accumulate_persistent(-30, 0, (1, 100), (1, 100));
        assert_eq!(ox, 0);
        assert_eq!(oy, 0);
        assert_eq!(acc.remainder_x, 50);

        // Cross zero: total = 50 - 80 = -30, remainder becomes negative.
        // No tap fires (still sub-threshold), but the total is now signed.
        let (ox, oy) = acc.accumulate_persistent(-80, 0, (1, 100), (1, 100));
        assert_eq!(ox, 0);
        assert_eq!(oy, 0);
        assert_eq!(acc.remainder_x, -30);
    }

    #[test]
    fn test_motion_accumulator_persistent_reset_x_and_y() {
        // reset_x() and reset_y() clear the running total of one axis only,
        // leaving the other axis intact. The caret handler uses these on
        // sign change so a stale total in the previous direction cannot
        // bleed into the next sample.
        let mut acc = MotionAccumulator::default();
        acc.accumulate_persistent(80, 80, (1, 100), (1, 100));
        assert_eq!(acc.remainder_x, 80);
        assert_eq!(acc.remainder_y, 80);

        acc.reset_x();
        assert_eq!(acc.remainder_x, 0);
        assert_eq!(acc.remainder_y, 80);

        // Y continues to build; X is fresh
        let (ox, oy) = acc.accumulate_persistent(30, 30, (1, 100), (1, 100));
        assert_eq!(ox, 0); // 30 / 100
        assert_eq!(oy, 1); // (80 + 30) / 100
        assert_eq!(acc.remainder_x, 30);
        assert_eq!(acc.remainder_y, 110);

        acc.reset_y();
        assert_eq!(acc.remainder_x, 30);
        assert_eq!(acc.remainder_y, 0);
    }

    #[test]
    fn test_motion_accumulator_persistent_asymmetric_divisors() {
        // Different divisors on X and Y are handled independently. Even
        // though the current CaretConfig uses the same divisor on both
        // axes, the accumulator must work when they differ.
        let mut acc = MotionAccumulator::default();
        let (ox, oy) = acc.accumulate_persistent(10, 10, (1, 2), (1, 5));
        assert_eq!(ox, 5); // 10 / 2
        assert_eq!(oy, 2); // 10 / 5
        assert_eq!(acc.remainder_x, 10);
        assert_eq!(acc.remainder_y, 10);
    }

    #[test]
    fn test_motion_accumulator_persistent_divisor_edge_cases() {
        // divisor=1: every unit becomes output; remainder still tracks
        // the full signed total so successive calls keep growing it.
        let mut acc = MotionAccumulator::default();
        let (ox, oy) = acc.accumulate_persistent(7, -3, (1, 1), (1, 1));
        assert_eq!(ox, 7);
        assert_eq!(oy, -3);
        assert_eq!(acc.remainder_x, 7);
        assert_eq!(acc.remainder_y, -3);

        // divisor=0 on X: axis is disabled (output 0, remainder_x = 0).
        // divisor=255 on Y: maximal u8 divisor; 50/255 = 0, remainder_y = 50.
        let mut acc = MotionAccumulator::default();
        let (ox, oy) = acc.accumulate_persistent(50, 50, (1, 0), (1, 255));
        assert_eq!(ox, 0);
        assert_eq!(oy, 0);
        assert_eq!(acc.remainder_x, 0);
        assert_eq!(acc.remainder_y, 50);
    }

    // === compute_caret_taps tests ===

    fn cfg() -> CaretConfig {
        CaretConfig::default()
    }

    fn acc() -> MotionAccumulator {
        MotionAccumulator::default()
    }

    #[test]
    fn test_compute_caret_taps_zero_motion_returns_none() {
        let mut a = acc();
        assert!(compute_caret_taps(0, 0, &mut a, &cfg()).is_none());
    }

    #[test]
    fn test_compute_caret_taps_sub_threshold_returns_none() {
        let mut a = acc();
        // |50|+|50| = 100, exactly at threshold → no tap
        assert!(compute_caret_taps(50, 50, &mut a, &cfg()).is_none());
        // Accumulator still tracks the running total even when sub-threshold
        assert_eq!(a.remainder_x, 50);
        assert_eq!(a.remainder_y, 50);
    }

    #[test]
    fn test_compute_caret_taps_x_dominant_default_right() {
        let mut a = acc();
        let result = compute_caret_taps(150, 30, &mut a, &cfg());
        // |150|+|30| = 180 > 100. X dominant (150 >= 30). dx>0 + !invert → Right.
        // Loop: reduce_x=-100 → total=(50, 0), |50|+|0|=50<=100 → stop.
        assert_eq!(result, Some((HidKeyCode::Right, 1)));
        assert_eq!(a.remainder_x, 50);
        assert_eq!(a.remainder_y, 0); // non-dominant reset
    }

    #[test]
    fn test_compute_caret_taps_x_dominant_negative_is_left() {
        let mut a = acc();
        let result = compute_caret_taps(-150, 30, &mut a, &cfg());
        assert_eq!(result, Some((HidKeyCode::Left, 1)));
    }

    #[test]
    fn test_compute_caret_taps_y_dominant_default_is_down() {
        let mut a = acc();
        let result = compute_caret_taps(30, 150, &mut a, &cfg());
        // Y dominant, dy>0, !invert → Down (default +Y = down per HID)
        assert_eq!(result, Some((HidKeyCode::Down, 1)));
        assert_eq!(a.remainder_x, 0); // non-dominant reset
        assert_eq!(a.remainder_y, 50);
    }

    #[test]
    fn test_compute_caret_taps_invert_y_flips_to_up() {
        let mut a = acc();
        let mut c = cfg();
        c.invert_y = true;
        let result = compute_caret_taps(30, 150, &mut a, &c);
        // dy>0 + invert_y → Up
        assert_eq!(result, Some((HidKeyCode::Up, 1)));
    }

    #[test]
    fn test_compute_caret_taps_invert_x_flips_to_left() {
        let mut a = acc();
        let mut c = cfg();
        c.invert_x = true;
        let result = compute_caret_taps(150, 30, &mut a, &c);
        // dx>0 + invert_x → Left
        assert_eq!(result, Some((HidKeyCode::Left, 1)));
    }

    #[test]
    fn test_compute_caret_taps_multiple_taps_in_one_event() {
        let mut a = acc();
        let result = compute_caret_taps(250, 0, &mut a, &cfg());
        // X dominant, |250|=250, threshold=100 → 2 taps
        // Iter 1: reduce_x=-100 → total=(150, 0), |150|>100 → tap
        // Iter 2: reduce_x=-100 → total=(50, 0), |50|<=100 → stop
        assert_eq!(result, Some((HidKeyCode::Right, 2)));
        assert_eq!(a.remainder_x, 50);
        assert_eq!(a.remainder_y, 0);
    }

    #[test]
    fn test_compute_caret_taps_sub_threshold_accumulates_across_calls() {
        let mut a = acc();
        // 3 calls of (20, 20): total grows (20,20)→(40,40)→(60,60)
        assert!(compute_caret_taps(20, 20, &mut a, &cfg()).is_none()); // 40
        assert!(compute_caret_taps(20, 20, &mut a, &cfg()).is_none()); // 80
        // 3rd call: |60|+|60|=120 > 100 → tap
        assert_eq!(compute_caret_taps(20, 20, &mut a, &cfg()), Some((HidKeyCode::Right, 1)));
    }

    #[test]
    fn test_compute_caret_taps_zero_divisor_disables_axis() {
        let mut a = acc();
        let mut c = cfg();
        c.disable_x = true;
        // dx=0, dy=120. |0|+|120|=120 > 100 → tap. Y dominant. dy>0 + !invert → Down.
        assert_eq!(compute_caret_taps(0, 120, &mut a, &c), Some((HidKeyCode::Down, 1)));
    }

    #[test]
    fn test_compute_caret_taps_direction_change_works() {
        let mut a = acc();
        // First a Right tap
        assert_eq!(
            compute_caret_taps(150, 30, &mut a, &cfg()),
            Some((HidKeyCode::Right, 1))
        );
        // After: remainder_x = 50, remainder_y = 0 (reset)
        assert_eq!(a.remainder_x, 50);
        assert_eq!(a.remainder_y, 0);

        // Now move left. -200 + 50 (carry-over) = -150 → |-150|=150>100 → tap
        assert_eq!(compute_caret_taps(-200, 0, &mut a, &cfg()), Some((HidKeyCode::Left, 1)));
    }

    #[test]
    fn test_compute_caret_taps_threshold_at_exactly_boundary() {
        let mut a = acc();
        // |100|+|0| = 100, exactly threshold → no tap
        assert!(compute_caret_taps(100, 0, &mut a, &cfg()).is_none());
        assert_eq!(a.remainder_x, 100);
        // One more unit pushes over
        assert_eq!(compute_caret_taps(1, 0, &mut a, &cfg()), Some((HidKeyCode::Right, 1)));
    }

    #[test]
    fn test_compute_caret_taps_diagonal_motion() {
        let mut a = acc();
        let result = compute_caret_taps(250, 250, &mut a, &cfg());
        // X dominant, |250|=250, threshold=100 → 2 taps
        // Iter 1: reduce_x=-100 → total=(150, 0), |150|>100 → tap
        // Iter 2: reduce_x=-100 → total=(50, 0), |50|<=100 → stop
        assert_eq!(result, Some((HidKeyCode::Right, 2)));
        assert_eq!(a.remainder_x, 50);
        assert_eq!(a.remainder_y, 0);
    }

    // === PointingMode tests ===

    #[test]
    fn test_pointing_mode_default_is_cursor() {
        assert_eq!(PointingMode::default(), PointingMode::Cursor(CursorConfig::default()));
    }

    #[test]
    fn test_pointing_mode_array_default() {
        let modes: [PointingMode; 4] = [PointingMode::default(); 4];
        for mode in &modes {
            assert_eq!(*mode, PointingMode::Cursor(CursorConfig::default()));
        }
    }

    #[test]
    fn test_motion_accumulator_change_resets_accumulator() {
        let mut acc = MotionAccumulator::default();
        acc.accumulate(3, 5, (1, 8), (1, 8));
        assert_eq!(acc.remainder_x, 3);
        assert_eq!(acc.remainder_y, 5);

        // Simulate what on_layer_change_event does
        acc.reset();
        assert_eq!(acc.remainder_x, 0);
        assert_eq!(acc.remainder_y, 0);
    }

    #[test]
    fn test_pointing_cursor_multiplier_scales_motion() {
        let config = CursorConfig {
            multiplier_x: 2,
            multiplier_y: 3,
            invert_x: false,
            invert_y: false,
        };
        assert_eq!(10 * config.multiplier_x as i16, 20);
        assert_eq!(10 * config.multiplier_y as i16, 30);
    }

    #[test]
    fn test_pointing_cursor_invert_axes() {
        let config = CursorConfig {
            multiplier_x: 1,
            multiplier_y: 1,
            invert_x: true,
            invert_y: true,
        };
        assert_eq!(-(10 * config.multiplier_x as i16), -10);
        assert_eq!(-(10 * config.multiplier_y as i16), -10);
    }

    // === Integration tests for PointingProcessor ===

    #[test]
    fn test_pointing_processor_mode_selection() {
        // Test that the processor correctly selects the mode based on current layer
        let modes = [
            PointingMode::Cursor(CursorConfig::default()),
            PointingMode::Scroll(ScrollConfig::default()),
            PointingMode::Sniper(SniperConfig {
                multiplier: 1,
                divisor: 4,
                invert_x: false,
                invert_y: false,
            }),
            PointingMode::Caret(CaretConfig::default()),
            PointingMode::Cursor(CursorConfig::default()),
        ];

        // Verify all modes are correctly stored
        for (i, expected_mode) in modes.iter().enumerate() {
            assert_eq!(&modes[i], expected_mode);
        }
    }

    #[test]
    fn test_pointing_scroll_mode_zero_motion_prevention() {
        let mut acc = MotionAccumulator::default();
        let config = ScrollConfig {
            multiplier_x: 1,
            multiplier_y: 1,
            divisor_x: 8,
            divisor_y: 8,
            invert_x: false,
            invert_y: false,
        };

        // Small motion that doesn't produce output
        let (sx, sy) = acc.accumulate(
            3,
            3,
            (config.multiplier_x, config.divisor_x),
            (config.multiplier_y, config.divisor_y),
        );
        assert_eq!(sx, 0);
        assert_eq!(sy, 0);

        // Verify remainder is kept
        assert_eq!(acc.remainder_x, 3);
        assert_eq!(acc.remainder_y, 3);

        // Additional motion should accumulate
        let (sx, sy) = acc.accumulate(
            6,
            6,
            (config.multiplier_x, config.divisor_x),
            (config.multiplier_y, config.divisor_y),
        );
        assert_eq!(sx, 1); // (3+6)/8 = 1 remainder 1
        assert_eq!(sy, 1);
        assert_eq!(acc.remainder_x, 1);
        assert_eq!(acc.remainder_y, 1);
    }

    #[test]
    fn test_pointing_sniper_mode_divisor() {
        let mut acc = MotionAccumulator::default();
        let config = SniperConfig {
            multiplier: 1,
            divisor: 4,
            invert_x: false,
            invert_y: false,
        };

        // Test that motion is divided correctly
        let (sx, sy) = acc.accumulate(
            10,
            -10,
            (config.multiplier, config.divisor),
            (config.multiplier, config.divisor),
        );
        assert_eq!(sx, 2); // 10/4 = 2 remainder 2
        assert_eq!(sy, -2); // -10/4 = -2 remainder -2
        assert_eq!(acc.remainder_x, 2);
        assert_eq!(acc.remainder_y, -2);
    }

    #[test]
    fn test_motion_accumulator_negative_motion() {
        let mut acc = MotionAccumulator::default();

        // Test negative motion with divisor
        let (ox, oy) = acc.accumulate(-15, -20, (1, 4), (1, 5));
        assert_eq!(ox, -3); // -15/4 = -3 remainder -3
        assert_eq!(oy, -4); // -20/5 = -4 remainder 0
        assert_eq!(acc.remainder_x, -3);
        assert_eq!(acc.remainder_y, 0);

        // Mix positive and negative
        let (ox, oy) = acc.accumulate(5, 10, (1, 4), (1, 5));
        assert_eq!(ox, 0); // (-3+5)/4 = 0 remainder 2
        assert_eq!(oy, 2); // (0+10)/5 = 2 remainder 0
        assert_eq!(acc.remainder_x, 2);
        assert_eq!(acc.remainder_y, 0);
    }

    #[test]
    fn test_pointing_scroll_config_default_values() {
        let config = ScrollConfig::default();
        assert_eq!(config.divisor_x, 8);
        assert_eq!(config.divisor_y, 8);
        assert!(!config.invert_x);
        assert!(!config.invert_y);
    }

    #[test]
    fn test_pointing_sniper_config_default_values() {
        let config = SniperConfig::default();
        assert_eq!(config.divisor, 4);
        assert!(!config.invert_x);
        assert!(!config.invert_y);
    }

    #[test]
    fn test_pointing_scroll_config_invert_y() {
        // invert_y=true means positive sensor Y → positive wheel (reversed from default)
        // Default (invert_y=false): sensor +Y → wheel -1 (scroll up)
        // With invert_y=true:        sensor +Y → wheel +1 (scroll down)
        let mut acc_default = MotionAccumulator::default();
        let mut acc_inverted = MotionAccumulator::default();

        let divisor = 1u8;
        let (_, sy_default) = acc_default.accumulate(0, 10, (1, divisor), (1, divisor));
        let (_, sy_inverted) = acc_inverted.accumulate(0, 10, (1, divisor), (1, divisor));

        // Default: wheel = -sy = -10
        let wheel_default = -sy_default;
        // Inverted: wheel = sy = 10
        let wheel_inverted = sy_inverted;

        assert_eq!(wheel_default, -10);
        assert_eq!(wheel_inverted, 10);
    }

    #[test]
    fn test_pointing_sniper_config_invert_axes() {
        let mut acc = MotionAccumulator::default();
        let config = SniperConfig {
            multiplier: 1,
            divisor: 1,
            invert_x: true,
            invert_y: true,
        };

        let (sx, sy) = acc.accumulate(
            5,
            -3,
            (config.multiplier, config.divisor),
            (config.multiplier, config.divisor),
        );
        let out_x = if config.invert_x { -sx } else { sx };
        let out_y = if config.invert_y { -sy } else { sy };

        assert_eq!(out_x, -5);
        assert_eq!(out_y, 3);
    }

    #[test]
    fn test_pointing_scroll_mode_asymmetric_divisors() {
        let mut acc = MotionAccumulator::default();
        let config = ScrollConfig {
            multiplier_x: 1,
            multiplier_y: 1,
            divisor_x: 4,
            divisor_y: 8,
            invert_x: false,
            invert_y: false,
        };

        // Test asymmetric divisors
        let (sx, sy) = acc.accumulate(
            16,
            16,
            (config.multiplier_x, config.divisor_x),
            (config.multiplier_x, config.divisor_y),
        );
        assert_eq!(sx, 4); // 16/4 = 4
        assert_eq!(sy, 2); // 16/8 = 2
    }

    #[test]
    fn test_pointing_scroll_multiplier_amplifies_motion() {
        let mut acc = MotionAccumulator::default();
        let config = ScrollConfig {
            multiplier_x: 3,
            multiplier_y: 3,
            divisor_x: 8,
            divisor_y: 8,
            invert_x: false,
            invert_y: false,
        };
        let (sx, sy) = acc.accumulate(
            10,
            10,
            (config.multiplier_x, config.divisor_x),
            (config.multiplier_y, config.divisor_y),
        );
        assert_eq!(sx, 3); // (0+10*3)/8 = 3 r6
        assert_eq!(sy, 3);
        assert_eq!(acc.remainder_x, 6);
        assert_eq!(acc.remainder_y, 6);
    }

    #[test]
    fn test_pointing_scroll_asymmetric_multipliers() {
        let mut acc = MotionAccumulator::default();
        let config = ScrollConfig {
            multiplier_x: 2,
            multiplier_y: 3,
            divisor_x: 8,
            divisor_y: 8,
            invert_x: false,
            invert_y: false,
        };
        let (sx, sy) = acc.accumulate(
            10,
            -10,
            (config.multiplier_x, config.divisor_x),
            (config.multiplier_y, config.divisor_y),
        );
        assert_eq!(sx, 2); // (0+10*2)/8 = 2 r4
        assert_eq!(sy, -3); // (0+(-10)*3)/8 = -3 r-6
        assert_eq!(acc.remainder_x, 4);
        assert_eq!(acc.remainder_y, -6);
    }

    #[test]
    fn test_pointing_scroll_multiplier_accumulates_remainder() {
        let mut acc = MotionAccumulator::default();
        let config = ScrollConfig {
            multiplier_x: 3,
            multiplier_y: 3,
            divisor_x: 8,
            divisor_y: 8,
            invert_x: false,
            invert_y: false,
        };
        // First call: sub-threshold, only remainder accumulates
        let (sx, sy) = acc.accumulate(
            2,
            2,
            (config.multiplier_x, config.divisor_x),
            (config.multiplier_y, config.divisor_y),
        );
        assert_eq!(sx, 0); // (0+2*3)/8 = 0 r6
        assert_eq!(sy, 0);
        assert_eq!(acc.remainder_x, 6);
        assert_eq!(acc.remainder_y, 6);

        // Second call: crosses threshold, multiplier applies to remainder too
        let (sx, sy) = acc.accumulate(
            2,
            2,
            (config.multiplier_x, config.divisor_x),
            (config.multiplier_y, config.divisor_y),
        );
        assert_eq!(sx, 1); // (6+2*3)/8 = 12/8 = 1 r4
        assert_eq!(sy, 1);
        assert_eq!(acc.remainder_x, 4);
        assert_eq!(acc.remainder_y, 4);
    }

    #[test]
    fn test_pointing_sniper_multiplier_amplifies_motion() {
        let mut acc = MotionAccumulator::default();
        let config = SniperConfig {
            multiplier: 3,
            divisor: 4,
            invert_x: false,
            invert_y: false,
        };
        let (sx, sy) = acc.accumulate(
            5,
            0,
            (config.multiplier, config.divisor),
            (config.multiplier, config.divisor),
        );
        assert_eq!(sx, 3); // (0+5*3)/4 = 3 r3
        assert_eq!(sy, 0);
        assert_eq!(acc.remainder_x, 3);
        assert_eq!(acc.remainder_y, 0);
    }

    #[test]
    fn test_pointing_sniper_multiplier_with_negative() {
        let mut acc = MotionAccumulator::default();
        let config = SniperConfig {
            multiplier: 3,
            divisor: 4,
            invert_x: false,
            invert_y: false,
        };
        let (sx, sy) = acc.accumulate(
            -3,
            0,
            (config.multiplier, config.divisor),
            (config.multiplier, config.divisor),
        );
        assert_eq!(sx, -2); // (0+(-3)*3)/4 = -9/4 = -2 r-1
        assert_eq!(sy, 0);
        assert_eq!(acc.remainder_x, -1);
        assert_eq!(acc.remainder_y, 0);
    }

    #[test]
    fn test_pointing_layer_mode_bounds_checking() {
        // Test that modes array is correctly sized
        let modes: [PointingMode; 8] = [PointingMode::default(); 8];
        assert_eq!(modes.len(), 8);

        // Verify all default to Cursor
        for mode in &modes {
            assert_eq!(*mode, PointingMode::Cursor(CursorConfig::default()));
        }
    }

    #[test]
    fn test_motion_accumulator_saturation() {
        let mut acc = MotionAccumulator::default();

        // Test with large values that might overflow
        let (ox, oy) = acc.accumulate(i16::MAX, i16::MAX, (1, 1), (1, 1));
        assert_eq!(ox, i16::MAX);
        assert_eq!(oy, i16::MAX);

        // Reset and test negative saturation
        acc.reset();
        let (ox, oy) = acc.accumulate(i16::MIN, i16::MIN, (1, 1), (1, 1));
        assert_eq!(ox, i16::MIN);
        assert_eq!(oy, i16::MIN);
    }
}
