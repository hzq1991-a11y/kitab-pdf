//! Dump one sorted Han character inventory per page for comparison with a reference reader.
use kitab_pdf_scene::{hayro_syntax::Pdf, text::reading_chars};
fn main() {
    let mut args = std::env::args_os().skip(1);
    let pdf = Pdf::new(std::fs::read(args.next().expect("PDF")).unwrap()).unwrap();
    let mut output = String::new();
    for i in 0..pdf.pages().len() {
        let mut han: Vec<_> = reading_chars(&pdf, i)
            .unwrap()
            .into_iter()
            .map(|c| c.ch)
            .filter(|c| ('\u{4e00}'..='\u{9fff}').contains(c))
            .collect();
        han.sort_unstable();
        output.extend(han);
        output.push('\n');
    }
    std::fs::write(args.next().expect("output file"), output).unwrap();
}
