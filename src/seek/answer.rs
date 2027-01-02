//! 聚焦的即时答案。只识别数字、运算符和已知单位，不运行用户输入的代码。

pub(super) enum Answer {
    Number(String),
    Quantity(String),
}

pub(super) fn solve(query: &str) -> Option<Answer> {
    let q = query.trim();
    if q.chars().count() > 200 || !q.as_bytes().iter().any(u8::is_ascii_digit) { return None; }
    let q = q.replace(['−', '－'], "-").replace('＋', "+").replace(['×', '＊'], "*")
        .replace(['÷', '／'], "/").replace('（', "(").replace('）', ")").replace('＝', "=");
    let explicit = q.starts_with('=') || q.ends_with('=');
    let s = q.strip_prefix('=').unwrap_or(&q);
    let s = s.strip_suffix('=').unwrap_or(s).trim();
    if let Some((v, unit)) = convert(s) {
        return Some(Answer::Quantity(format!("{} {unit}", display(v)?)));
    }
    let mut expr = Expr { rest: s, operator: false };
    let v = expr.parse(0, 0)?;
    if !expr.rest.is_empty() || !(expr.operator || explicit) { return None; }
    Some(Answer::Number(display(v)?))
}

fn display(v: f64) -> Option<String> {
    if !v.is_finite() { return None; }
    if v == 0. { return Some("0".into()); }
    // 12 位有效数字，避免把 0.1+0.2 的浮点尾差直接展示给用户。
    let rounded: f64 = format!("{v:.11e}").parse().ok()?;
    if !rounded.is_finite() { return None; }
    Some(if (1e-9..1e15).contains(&rounded.abs()) { rounded.to_string() } else { format!("{rounded:e}") })
}

struct Expr<'a> { rest: &'a str, operator: bool }

impl Expr<'_> {
    fn take(&mut self, c: char) -> bool {
        if let Some(t) = self.rest.strip_prefix(c) { self.rest = t.trim_start(); true } else { false }
    }

    fn number(&mut self) -> Option<f64> {
        let n = self.rest.bytes().take_while(|b| b.is_ascii_digit() || *b == b'.').count();
        let (num, rest) = self.rest.split_at(n);
        self.rest = rest.trim_start();
        num.parse().ok()
    }

    // 幂右结合，优先级高于负号。限制括号、幂和连续正负号的递归深度。
    fn parse(&mut self, min: u8, depth: u8) -> Option<f64> {
        if depth >= 32 { return None; }
        let mut v = if self.take('-') { -self.parse(3, depth + 1)? }
            else if self.take('+') { self.parse(3, depth + 1)? }
            else if self.take('(') {
                let value = self.parse(0, depth + 1)?;
                if !self.take(')') { return None; }
                value
            } else { self.number()? };
        loop {
            let Some(op) = self.rest.chars().next() else { break };
            // 5%2 取余，50% 和 50%*2 使用后缀百分号，优先于乘除。
            if op == '%' && !self.rest[1..].trim_start().starts_with(|c: char| c.is_ascii_digit() || c == '.' || c == '(') {
                self.take(op);
                self.operator = true;
                v /= 100.;
                continue;
            }
            let precedence = match op { '+' | '-' => 1, '*' | '/' | '%' => 2, '^' => 4, _ => break };
            if precedence < min { break; }
            self.take(op);
            self.operator = true;
            let b = self.parse(if op == '^' { precedence } else { precedence + 1 }, depth + 1)?;
            v = match op {
                '+' => v + b, '-' => v - b, '*' => v * b, '/' => v / b, '%' => v % b, '^' => v.powf(b),
                _ => unreachable!(),
            };
            if !v.is_finite() { return None; }
        }
        Some(v)
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Kind { Length, Area, Volume, Mass, Time, Speed, Data, Temperature }

// 折算到每类基准单位的倍率、偏移。例如华氏度先减 32 再乘 5/9。
fn unit(label: &str) -> Option<(Kind, f64, f64)> {
    use Kind::*;
    let (kind, factor) = match label.to_ascii_lowercase().as_str() {
        "mm" | "毫米" => (Length, 0.001),
        "cm" | "厘米" | "公分" => (Length, 0.01),
        "m" | "meter" | "meters" | "metre" | "metres" | "米" | "公尺" => (Length, 1.),
        "km" | "kilometer" | "kilometers" | "kilometre" | "kilometres" | "千米" | "公里" => (Length, 1000.),
        "in" | "inch" | "inches" | "英寸" | "吋" => (Length, 0.0254),
        "ft" | "foot" | "feet" | "英尺" | "呎" => (Length, 0.3048),
        "yd" | "yard" | "yards" | "码" | "碼" => (Length, 0.9144),
        "mi" | "mile" | "miles" | "英里" => (Length, 1609.344),
        "cm²" | "cm2" | "平方厘米" => (Area, 0.0001),
        "m²" | "m2" | "平方米" | "平米" | "平方公尺" => (Area, 1.),
        "km²" | "km2" | "平方公里" | "平方千米" => (Area, 1e6),
        "ft²" | "ft2" | "sqft" | "平方英尺" => (Area, 0.09290304),
        "ha" | "公顷" | "公頃" => (Area, 1e4),
        "亩" | "畝" => (Area, 1e4 / 15.),
        "ml" | "毫升" | "cm³" | "cm3" | "立方厘米" => (Volume, 0.001),
        "l" | "liter" | "liters" | "litre" | "litres" | "升" | "公升" => (Volume, 1.),
        "m³" | "m3" | "立方米" => (Volume, 1000.),
        "gal" | "gallon" | "gallons" | "美制加仑" | "美制加侖" => (Volume, 3.785411784),
        "mg" | "毫克" => (Mass, 0.001),
        "g" | "gram" | "grams" | "克" | "公克" => (Mass, 1.),
        "kg" | "kilogram" | "kilograms" | "千克" | "公斤" => (Mass, 1000.),
        "斤" | "市斤" => (Mass, 500.),
        "t" | "tonne" | "tonnes" | "吨" | "噸" => (Mass, 1e6),
        "lb" | "lbs" | "pound" | "pounds" | "磅" => (Mass, 453.59237),
        "oz" | "ounce" | "ounces" | "盎司" => (Mass, 28.349523125),
        "ms" | "毫秒" => (Time, 0.001),
        "s" | "sec" | "second" | "seconds" | "秒" => (Time, 1.),
        "min" | "minute" | "minutes" | "分" | "分钟" | "分鐘" => (Time, 60.),
        "h" | "hr" | "hour" | "hours" | "小时" | "小時" | "时" | "時" => (Time, 3600.),
        "d" | "day" | "days" | "天" | "日" => (Time, 86400.),
        "wk" | "week" | "weeks" | "周" | "週" | "星期" => (Time, 604800.),
        "m/s" | "mps" | "米/秒" => (Speed, 1.),
        "km/h" | "kmh" | "kph" | "公里/小时" | "千米/小时" | "公里/小時" => (Speed, 1. / 3.6),
        "mph" | "英里/小时" | "英里/小時" => (Speed, 0.44704),
        "bit" | "bits" | "比特" | "位" => (Data, 0.125),
        "b" | "byte" | "bytes" | "字节" | "位元組" => (Data, 1.),
        "kb" => (Data, 1e3),
        "mb" => (Data, 1e6),
        "gb" => (Data, 1e9),
        "tb" => (Data, 1e12),
        "kib" => (Data, 1024.),
        "mib" => (Data, 1048576.),
        "gib" => (Data, 1073741824.),
        "tib" => (Data, 1099511627776.),
        "c" | "°c" | "℃" | "celsius" | "摄氏度" | "攝氏度" => (Temperature, 1.),
        "f" | "°f" | "℉" | "fahrenheit" | "华氏度" | "華氏度" => return Some((Temperature, 5. / 9., 32.)),
        "k" | "kelvin" | "开尔文" | "開爾文" => return Some((Temperature, 1., 273.15)),
        _ => return None,
    };
    Some((kind, factor, 0.))
}

fn convert(s: &str) -> Option<(f64, &str)> {
    let mut expr = Expr { rest: s, operator: false };
    let sign = if expr.take('-') { -1. } else { expr.take('+'); 1. };
    let v = expr.number()? * sign;
    let tail = expr.rest;
    if !tail.starts_with(|c: char| c.is_alphabetic() || matches!(c, '°' | '℃' | '℉')) { return None; }
    for (i, _) in tail.char_indices().skip(1).take(16) {
        let Some((kind, from, offset)) = unit(&tail[..i]) else { continue };
        let rest = tail[i..].trim_start();
        let target = ["换算成", "換算成", "换算为", "換算為", "等于", "等於", "转", "轉", "到", "=", "→", "->", "to", "in"]
            .iter().find_map(|k| rest.get(..k.len()).filter(|s| s.eq_ignore_ascii_case(k)).map(|_| &rest[k.len()..]));
        if target.is_none() && rest.len() == tail.len() - i { continue; }
        let target = target.unwrap_or(rest).trim_start();
        let target = target.strip_prefix("多少").unwrap_or(target).trim_start();
        let Some((to_kind, to, shift)) = unit(target) else { continue };
        if kind == to_kind { return Some((((v - offset) * from) / to + shift, target)); }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    fn result(s: &str) -> Option<String> {
        solve(s).map(|a| match a { Answer::Number(n) | Answer::Quantity(n) => n })
    }
    #[test]
    fn precedence_and_precision() {
        for (q, answer) in [("（3＋2）×4÷2", "10"), ("2^3^2", "512"), ("-2^2", "-4"),
            ("2^-2", "0.25"), ("0.1 + .2", "0.3"), ("= 3", "3"), ("5%2", "1"),
            ("200 * 15%", "30"), ("10 / 50%", "20"), ("(1-7)*-2=", "12"), ("1/1000000000000", "1e-12")] {
            assert_eq!(result(q).as_deref(), Some(answer), "{q}");
        }
    }
    #[test]
    fn units_use_compatible_dimensions_and_temperature_offsets() {
        for (q, answer) in [("3 km to m", "3000 m"), ("2.5公里等于多少米", "2500 米"),
            ("12 in in ft", "1 ft"), ("1米转厘米", "100 厘米"), ("2.5 kg 转 斤", "5 斤"),
            ("1.5 小時 = 分鐘", "90 分鐘"), ("36km/h→m/s", "10 m/s"), ("1m³ L", "1000 L"),
            ("-40℃转℉", "-40 ℉"), ("32°F to °C", "0 °C"), ("0 °C to K", "273.15 K"),
            ("1 GiB to MiB", "1024 MiB"), ("1GB to MB", "1000 MB"), ("1m2 to cm²", "10000 cm²")] {
            assert_eq!(result(q).as_deref(), Some(answer), "{q}");
        }
    }
    #[test]
    fn ordinary_searches_malformed_and_unbounded_inputs_are_ignored() {
        for q in ["", "3", "-8", "7-zip", "2 3+5", "1/0", "0%0", "2^12345", "(2+3", "1 +", "1h to kg",
            "1km to", "10GB/s", "calc.exe", "2+3;exit", "1/2.txt", &format!("{}1+2", "-".repeat(50)),
            &format!("{}1", "1+".repeat(101))] {
            assert!(solve(q).is_none(), "{q}");
        }
    }
}
