use std::collections::HashMap;

use quick_xml::escape::resolve_xml_entity;
use quick_xml::events::{BytesRef, Event};
use quick_xml::reader::Reader;
use quick_xml::XmlVersion;

use crate::error::GenIcamError;

/// One parsed XML element: tag name, attributes, child element indices, and concatenated direct
/// text content. A single-pass, read-only arena — GenICam XML doesn't need DOM mutation.
#[derive(Debug, Clone, Default)]
pub struct XmlElement {
    pub tag: String,
    pub attrs: HashMap<String, String>,
    pub children: Vec<usize>,
    pub text: String,
    /// Byte offset of the element's `<` in the document.
    pub offset: usize,
}

#[derive(Debug, Clone)]
pub struct XmlDom {
    pub elements: Vec<XmlElement>,
    pub root: usize,
}

impl XmlDom {
    pub fn get(&self, idx: usize) -> &XmlElement {
        &self.elements[idx]
    }

    pub fn child(&self, idx: usize, tag: &str) -> Option<usize> {
        self.elements[idx]
            .children
            .iter()
            .copied()
            .find(|&c| self.elements[c].tag == tag)
    }

    pub fn children_with_tag(&self, idx: usize, tag: &str) -> Vec<usize> {
        self.elements[idx]
            .children
            .iter()
            .copied()
            .filter(|&c| self.elements[c].tag == tag)
            .collect()
    }
}

pub fn parse(xml: &str) -> Result<XmlDom, GenIcamError> {
    parse_located(xml).map_err(|(e, _)| e)
}

/// [`parse`], with the byte offset where an error was found.
pub fn parse_located(xml: &str) -> Result<XmlDom, (GenIcamError, Option<usize>)> {
    // The position before an event can still be on the whitespace in front of the tag (it was
    // part of the previous text event), so element offsets are moved forward to their `<`.
    let tag_start = |pos: u64| {
        let pos = pos as usize;
        xml.get(pos..)
            .and_then(|rest| rest.find('<'))
            .map_or(pos, |i| pos + i)
    };
    // No `trim_text`: quick-xml reports `&lt;` etc. as separate `GeneralRef` events and would
    // trim every text piece between them, losing the spaces in `A &lt; B`. Each element's text
    // is trimmed once, when it closes.
    let mut reader = Reader::from_str(xml);

    let mut elements: Vec<XmlElement> = Vec::new();
    let mut stack: Vec<usize> = Vec::new();
    let mut buf = Vec::new();

    fn parse_attrs(e: &quick_xml::events::BytesStart) -> HashMap<String, String> {
        let mut attrs = HashMap::new();
        for attr in e.attributes().flatten() {
            let key = attr.key.as_ref().to_string();
            let value = attr
                .normalized_value(XmlVersion::Implicit1_0)
                .map(|v| v.into_owned())
                .unwrap_or_default();
            attrs.insert(key, value);
        }
        attrs
    }

    /// The text a character reference (`&#60;`, `&#x3C;`) or predefined entity (`&lt;`)
    /// stands for. GenICam XML declares no DTD, so any other entity is an error.
    fn resolve_ref(r: &BytesRef) -> Result<String, GenIcamError> {
        if r.is_char_ref() {
            return match r.resolve_char_ref() {
                Ok(Some(c)) => Ok(c.to_string()),
                Ok(None) | Err(_) => Err(GenIcamError::Xml(format!(
                    "invalid character reference &{};",
                    r.xml10_content()
                ))),
            };
        }
        let name = r.xml10_content();
        resolve_xml_entity(&name)
            .map(str::to_string)
            .ok_or_else(|| GenIcamError::Xml(format!("unknown entity &{name};")))
    }

    loop {
        let before = reader.buffer_position();
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let tag = e.name().as_ref().to_string();
                let attrs = parse_attrs(&e);
                let idx = elements.len();
                elements.push(XmlElement {
                    tag,
                    attrs,
                    children: Vec::new(),
                    text: String::new(),
                    offset: tag_start(before),
                });
                if let Some(&parent) = stack.last() {
                    elements[parent].children.push(idx);
                }
                stack.push(idx);
            }
            Ok(Event::Empty(e)) => {
                let tag = e.name().as_ref().to_string();
                let attrs = parse_attrs(&e);
                let idx = elements.len();
                elements.push(XmlElement {
                    tag,
                    attrs,
                    children: Vec::new(),
                    text: String::new(),
                    offset: tag_start(before),
                });
                if let Some(&parent) = stack.last() {
                    elements[parent].children.push(idx);
                }
            }
            Ok(Event::End(_)) => {
                if let Some(top) = stack.pop() {
                    let text = &mut elements[top].text;
                    let trimmed = text.trim();
                    if trimmed.len() != text.len() {
                        *text = trimmed.to_string();
                    }
                }
            }
            Ok(Event::Text(t)) => {
                if let Some(&top) = stack.last() {
                    elements[top].text.push_str(&t.xml10_content());
                }
            }
            Ok(Event::GeneralRef(r)) => {
                let resolved = resolve_ref(&r).map_err(|e| (e, Some(tag_start(before))))?;
                if let Some(&top) = stack.last() {
                    elements[top].text.push_str(&resolved);
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => {
                return Err((
                    GenIcamError::Xml(e.to_string()),
                    Some(reader.error_position() as usize),
                ))
            }
            _ => {}
        }
        buf.clear();
    }

    if let Some(&open) = stack.last() {
        let el = &elements[open];
        return Err((
            GenIcamError::Xml(format!("element <{}> is not closed", el.tag)),
            Some(el.offset),
        ));
    }
    if elements.is_empty() {
        return Err((GenIcamError::Xml("empty document".to_string()), None));
    }
    Ok(XmlDom { elements, root: 0 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nested_elements_with_attributes_and_text() {
        let dom =
            parse(r#"<Root><Category Name="Cat"><pFeature>Width</pFeature></Category></Root>"#)
                .unwrap();
        assert_eq!(dom.get(dom.root).tag, "Root");
        let category = dom.child(dom.root, "Category").unwrap();
        assert_eq!(dom.get(category).attrs.get("Name").unwrap(), "Cat");
        let pfeature = dom.child(category, "pFeature").unwrap();
        assert_eq!(dom.get(pfeature).text, "Width");
    }

    #[test]
    fn handles_self_closing_tags() {
        let dom = parse(r#"<Root><Empty Name="X"/></Root>"#).unwrap();
        let empty = dom.child(dom.root, "Empty").unwrap();
        assert_eq!(dom.get(empty).attrs.get("Name").unwrap(), "X");
        assert!(dom.get(empty).children.is_empty());
    }

    #[test]
    fn malformed_xml_is_an_error_not_a_panic() {
        assert!(parse("<Root><Unclosed></Root>").is_err());
        assert!(parse("not xml at all <<<").is_err());
    }

    #[test]
    fn elements_record_the_offset_of_their_tag() {
        let xml = "<Root>\n  <A/>\n  <B>x</B>\n</Root>";
        let dom = parse(xml).unwrap();
        let a = dom.child(dom.root, "A").unwrap();
        let b = dom.child(dom.root, "B").unwrap();
        assert_eq!(dom.get(dom.root).offset, 0);
        assert_eq!(&xml[dom.get(a).offset..][..4], "<A/>");
        assert_eq!(&xml[dom.get(b).offset..][..3], "<B>");
    }

    #[test]
    fn errors_carry_the_offset_where_they_were_found() {
        let xml = "<Root>\n  <A></B>\n</Root>";
        let (_, at) = parse_located(xml).unwrap_err();
        assert_eq!(at, Some(xml.find("</B>").unwrap()));

        let xml = "<Root>\n  <Open>\n";
        let (e, at) = parse_located(xml).unwrap_err();
        assert!(e.to_string().contains("<Open>"), "{e}");
        assert_eq!(at, Some(xml.find("<Open>").unwrap()));
    }

    #[test]
    fn predefined_entities_in_text_are_resolved() {
        let dom = parse("<F><Formula>(A &lt; B) &amp;&amp; (C &gt;= D)</Formula></F>").unwrap();
        let formula = dom.child(dom.root, "Formula").unwrap();
        assert_eq!(dom.get(formula).text, "(A < B) && (C >= D)");

        let dom = parse("<R><S>&quot;x&quot; &apos;y&apos;</S></R>").unwrap();
        let s = dom.child(dom.root, "S").unwrap();
        assert_eq!(dom.get(s).text, r#""x" 'y'"#);
    }

    #[test]
    fn whitespace_next_to_an_entity_is_kept_and_text_is_trimmed() {
        let dom = parse("<R>\n  <D>\n    Foo &amp; bar  \n  </D>\n</R>").unwrap();
        let d = dom.child(dom.root, "D").unwrap();
        assert_eq!(dom.get(d).text, "Foo & bar");
        assert_eq!(
            dom.get(dom.root).text,
            "",
            "whitespace between children is dropped"
        );
    }

    #[test]
    fn character_references_are_resolved() {
        let dom = parse("<R><F>A &#60; B &#x3E; C</F></R>").unwrap();
        let f = dom.child(dom.root, "F").unwrap();
        assert_eq!(dom.get(f).text, "A < B > C");
    }

    #[test]
    fn entities_in_attributes_are_resolved() {
        let dom = parse(r#"<R><N Name="a&amp;b" Tip="&lt;&#65;&gt;"/></R>"#).unwrap();
        let n = dom.get(dom.child(dom.root, "N").unwrap());
        assert_eq!(n.attrs.get("Name").unwrap(), "a&b");
        assert_eq!(n.attrs.get("Tip").unwrap(), "<A>");
    }

    #[test]
    fn unknown_entity_is_an_error_not_a_panic() {
        let xml = "<R><F>A &nbsp; B</F></R>";
        let (e, at) = parse_located(xml).unwrap_err();
        assert!(e.to_string().contains("nbsp"), "{e}");
        assert!(at.is_some());
    }

    #[test]
    fn invalid_character_reference_is_an_error_not_a_panic() {
        assert!(parse("<R><F>&#xZZ;</F></R>").is_err());
        assert!(parse("<R><F>&#0;</F></R>").is_err());
        assert!(parse("<R><F>&#99999999999;</F></R>").is_err());
    }
}
