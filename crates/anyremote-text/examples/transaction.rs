//! Portable state example; no native input or document edits.
use anyremote_text::{Context, Operation, Preedit, Reply, Transactions};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut transactions = Transactions::default();
    let begin = Operation::Begin {
        context: 1,
        composition: 1,
    };
    begin.validate()?;
    // A native adapter reserves this only after its Begin succeeds.
    transactions.begin(1)?;
    let update = Operation::Update {
        composition: 1,
        serial: 1,
        preedit: Preedit {
            text: "你好".encode_utf16().collect(),
            cursor: 2,
            attributes: vec![0; 2],
        },
    };
    update.validate()?;
    transactions.check(1, 1)?;
    // After native application succeeds:
    transactions.applied(1, 1)?;
    transactions.end("committed")?;
    let reply = Reply::accepted(Context {
        epoch: 1,
        terminal: transactions.terminal().cloned(),
        ..Default::default()
    });
    reply.validate()?;
    println!("{}", reply.diagnostic());
    Ok(())
}
