// Two packages that ship as files share a third one.
import one from "one";
import two from "two";
import both from "both";
console.log("shared\t" + JSON.stringify([one.count(), two.count(), both.count()]));
