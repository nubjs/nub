const fs = require("node:fs");
const Papa = require("papaparse");
const pdfmake = require("pdfmake");
const Roboto = require("pdfmake/fonts/Roboto");
const { mean, median, standardDeviation } = require("simple-statistics");

pdfmake.addFonts(Roboto);
pdfmake.setUrlAccessPolicy(() => false);
pdfmake.setLocalAccessPolicy(() => true);

async function main() {
  const [input, output] = process.argv.slice(2);
  const { data } = Papa.parse(fs.readFileSync(input, "utf8"), { header: true, dynamicTyping: true, skipEmptyLines: true });
  const byRegion = Map.groupBy(data, (row) => row.region);
  const rows = [...byRegion].map(([region, sales]) => {
    const amounts = sales.map((s) => s.amount);
    return [region, mean(amounts).toFixed(2), median(amounts).toFixed(2), standardDeviation(amounts).toFixed(2)];
  });
  console.table(rows);

  await pdfmake
    .createPdf({
      compress: false,
      info: { title: "Sales", creationDate: new Date(0) },
      content: [
        { text: "Sales by region", bold: true, fontSize: 18 },
        { table: { headerRows: 1, body: [["Region", "Mean", "Median", "Deviation"], ...rows] } },
      ],
    })
    .write(output);

  const pdf = fs.readFileSync(output, "latin1");
  console.log(pdf.slice(0, 8), "pages:", pdf.match(/\/Type \/Page\b/g).length, "fonts:", [...new Set(pdf.match(/Roboto-\w+/g))].sort().join(", "));
  console.log("about", Math.round(pdf.length / 1000), "kB");
}

main();
