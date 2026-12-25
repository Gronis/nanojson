use crate::helpers::compiler_error;
use proc_macro::{Delimiter, Group, Ident, Span, TokenStream, TokenTree};

// ---- Public types ----

pub(crate) struct ParsedItem {
    pub name: String,
    #[allow(dead_code)]
    pub name_span: Span,
    /// Raw generic params (everything between `<` and `>`, exclusive), or empty.
    pub generics: Vec<TokenTree>,
    pub kind: ItemKind,
}

pub(crate) enum ItemKind {
    Struct(Vec<ParsedField>),
    Enum(Vec<ParsedVariant>),
}

pub(crate) struct ParsedField {
    pub name: String,
    #[allow(dead_code)]
    pub name_span: Span,
    /// Raw token trees for the field type.
    pub ty: Vec<TokenTree>,
    /// JSON key name (from `#[nanojson(rename = "...")]` or the field ident), as a Rust
    /// string literal with its quotes and escapes, ready to paste into generated code.
    pub json_name: String,
    /// If `#[nanojson(default)]` is present, use `Default::default()` when the
    /// field is absent from JSON instead of returning `MissingField`.
    pub has_default: bool,
    /// Callable used to decide whether this field should be omitted when serializing.
    pub skip_serializing_if: Option<String>,
}

pub(crate) struct ParsedVariant {
    pub name: String,
    #[allow(dead_code)]
    pub name_span: Span,
    pub fields: VariantFields,
    /// See [`ParsedField::json_name`].
    pub json_name: String,
}

pub(crate) enum VariantFields {
    Unit,
    /// Single-value tuple variant, e.g. `A(i32)`. Stores the inner type tokens.
    #[allow(dead_code)]
    Tuple(Vec<TokenTree>),
    Named(Vec<ParsedField>),
}

// ---- Token iterator helpers ----

struct Tokens {
    inner: Vec<TokenTree>,
    pos: usize,
}

impl Tokens {
    fn new(ts: TokenStream) -> Self {
        // A macro_rules fragment such as `$vis:vis` or `$attr:meta` arrives as a group without
        // delimiters. Put its tokens in line, so that they parse like tokens written by hand.
        fn flatten(ts: TokenStream, out: &mut Vec<TokenTree>) {
            for tt in ts {
                match tt {
                    TokenTree::Group(g) if g.delimiter() == Delimiter::None => {
                        flatten(g.stream(), out)
                    }
                    tt => out.push(tt),
                }
            }
        }
        let mut inner = Vec::new();
        flatten(ts, &mut inner);
        Self { inner, pos: 0 }
    }

    fn peek(&self) -> Option<&TokenTree> {
        self.inner.get(self.pos)
    }

    fn next(&mut self) -> Option<TokenTree> {
        if self.pos < self.inner.len() {
            let t = self.inner[self.pos].clone();
            self.pos += 1;
            Some(t)
        } else {
            None
        }
    }

    fn next_ident(&mut self) -> Result<Ident, TokenStream> {
        match self.next() {
            Some(TokenTree::Ident(i)) => Ok(i),
            Some(other) => compiler_error!(other, "expected identifier, got `{other}`"),
            None => compiler_error!("unexpected end of input, expected identifier"),
        }
    }

    fn skip_visibility(&mut self) {
        // pub / pub(crate) / pub(super) / pub(in path)
        if let Some(TokenTree::Ident(i)) = self.peek() {
            if i.to_string() == "pub" {
                self.pos += 1;
                // absorb optional (...)
                if let Some(TokenTree::Group(g)) = self.peek() {
                    if g.delimiter() == Delimiter::Parenthesis {
                        self.pos += 1;
                    }
                }
            }
        }
    }

    /// Collect a type up to (not including) a `,` at angle-bracket depth 0, consuming
    /// any trailing `,`. Angle brackets in generic parameters (e.g. `HashMap<String, V>`)
    /// are tracked so their inner commas are not mistaken for field separators.
    fn collect_until_comma(&mut self) -> Vec<TokenTree> {
        let mut out = Vec::new();
        let mut depth = 0usize;
        loop {
            match self.peek() {
                None => break,
                Some(TokenTree::Punct(p)) if p.as_char() == ',' && depth == 0 => {
                    self.pos += 1;
                    break;
                }
                Some(TokenTree::Punct(p)) if p.as_char() == '<' => {
                    depth += 1;
                    out.push(self.next().unwrap());
                }
                Some(TokenTree::Punct(p)) if p.as_char() == '>' => {
                    depth = depth.saturating_sub(1);
                    out.push(self.next().unwrap());
                }
                _ => out.push(self.next().unwrap()),
            }
        }
        out
    }

    /// Collect generic params between `<` and matching `>`.
    /// Assumes we've already seen that the next token is `<`.
    fn collect_generics(&mut self) -> Result<Vec<TokenTree>, TokenStream> {
        // The proc_macro tokenizer may give us `<` as a Punct or might have
        // already grouped things. For simplicity we handle the common cases:
        // - No generics: return empty immediately.
        // - `<T, U>`: collect token trees tracking depth.
        let is_lt = match self.peek() {
            Some(TokenTree::Punct(p)) if p.as_char() == '<' => true,
            _ => false,
        };
        if !is_lt {
            return Ok(Vec::new());
        }
        self.next(); // consume `<`
        let mut out = Vec::new();
        let mut depth = 1usize;
        loop {
            match self.next() {
                None => return compiler_error!("unexpected end of input inside generics"),
                Some(TokenTree::Punct(p)) if p.as_char() == '<' => {
                    depth += 1;
                    out.push(TokenTree::Punct(p));
                }
                Some(TokenTree::Punct(p)) if p.as_char() == '>' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                    out.push(TokenTree::Punct(p));
                }
                Some(t) => out.push(t),
            }
        }
        Ok(out)
    }
}

// ---- Attribute parsing ----

struct FieldAttrs {
    rename: Option<String>,
    has_default: bool,
    skip_serializing_if: Option<String>,
}

/// Accumulates `#[nanojson(...)]` attributes from a field's attribute list.
fn parse_attrs(attrs: &[TokenTree]) -> Result<FieldAttrs, TokenStream> {
    let mut result = FieldAttrs {
        rename: None,
        has_default: false,
        skip_serializing_if: None,
    };
    let mut i = 0;
    while i < attrs.len() {
        // Look for `# [ ... ]`
        if let TokenTree::Punct(p) = &attrs[i] {
            if p.as_char() == '#' {
                i += 1;
                if i >= attrs.len() {
                    break;
                }
                if let TokenTree::Group(g) = &attrs[i] {
                    if g.delimiter() == Delimiter::Bracket {
                        parse_nanojson_attr(g.stream(), &mut result)?;
                    }
                }
            }
        }
        i += 1;
    }
    Ok(result)
}

/// Parse the inside of `#[nanojson(...)]` and merge results into `out`.
fn parse_nanojson_attr(ts: TokenStream, out: &mut FieldAttrs) -> Result<(), TokenStream> {
    let mut toks = Tokens::new(ts);
    // First ident must be "nanojson"
    match toks.peek() {
        Some(TokenTree::Ident(i)) if i.to_string() == "nanojson" => {
            toks.next();
        }
        _ => return Ok(()), // not our attribute
    }
    // Expect `(...)`
    match toks.next() {
        Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Parenthesis => {
            let mut inner = Tokens::new(g.stream());
            while inner.peek().is_some() {
                let key = inner.next_ident()?;
                let key_str = key.to_string();
                match key_str.as_str() {
                    "default" => {
                        out.has_default = true;
                    }
                    "rename" => {
                        // consume `=`
                        match inner.next() {
                            Some(TokenTree::Punct(p)) if p.as_char() == '=' => {}
                            Some(other) => {
                                return compiler_error!(other, "expected `=` after `rename`")
                            }
                            None => return compiler_error!("expected `=` after `rename`"),
                        }
                        let value = match inner.next() {
                            Some(TokenTree::Literal(lit)) => {
                                let s = lit.to_string();
                                if s.starts_with('"') && s.ends_with('"') {
                                    s
                                } else {
                                    return compiler_error!(
                                        lit,
                                        "expected string literal for `rename`"
                                    );
                                }
                            }
                            Some(other) => {
                                return compiler_error!(
                                    other,
                                    "expected string literal for `rename`"
                                )
                            }
                            None => return compiler_error!("expected string literal for `rename`"),
                        };
                        out.rename = Some(value);
                    }
                    "skip_serializing_if" => {
                        match inner.next() {
                            Some(TokenTree::Punct(p)) if p.as_char() == '=' => {}
                            Some(other) => {
                                return compiler_error!(
                                    other,
                                    "expected `=` after `skip_serializing_if`"
                                )
                            }
                            None => {
                                return compiler_error!("expected `=` after `skip_serializing_if`")
                            }
                        }
                        let value = match inner.next() {
                            Some(TokenTree::Literal(lit)) => {
                                let s = lit.to_string();
                                if s.starts_with('"') && s.ends_with('"') {
                                    s[1..s.len() - 1].to_string()
                                } else {
                                    return compiler_error!(
                                        lit,
                                        "expected string literal for `skip_serializing_if`"
                                    );
                                }
                            }
                            Some(other) => {
                                return compiler_error!(
                                    other,
                                    "expected string literal for `skip_serializing_if`"
                                )
                            }
                            None => {
                                return compiler_error!(
                                    "expected string literal for `skip_serializing_if`"
                                )
                            }
                        };
                        out.skip_serializing_if = Some(value);
                    }
                    other => return compiler_error!(key, "unknown nanojson attribute `{other}`"),
                }
                // skip optional comma between attributes
                if let Some(TokenTree::Punct(p)) = inner.peek() {
                    if p.as_char() == ',' {
                        inner.next();
                    }
                }
            }
            Ok(())
        }
        Some(other) => compiler_error!(other, "expected `(...)` after `nanojson`"),
        None => Ok(()),
    }
}

// ---- Field parsing ----

fn parse_named_fields(group: Group) -> Result<Vec<ParsedField>, TokenStream> {
    let mut toks = Tokens::new(group.stream());
    let mut fields = Vec::new();

    loop {
        // Collect leading attributes
        let mut attrs: Vec<TokenTree> = Vec::new();
        loop {
            match toks.peek() {
                Some(TokenTree::Punct(p)) if p.as_char() == '#' => {
                    attrs.push(toks.next().unwrap());
                    match toks.next() {
                        Some(t @ TokenTree::Group(_)) => attrs.push(t),
                        Some(other) => return compiler_error!(other, "expected `[...]` after `#`"),
                        None => return compiler_error!("unexpected end of input after `#`"),
                    }
                }
                _ => break,
            }
        }

        toks.skip_visibility();

        // End of fields?
        if toks.peek().is_none() {
            break;
        }

        // Field name
        let name_ident = toks.next_ident()?;
        let name_str = name_ident.to_string();
        let name_span = name_ident.span();

        // `:`
        match toks.next() {
            Some(TokenTree::Punct(p)) if p.as_char() == ':' => {}
            Some(other) => return compiler_error!(other, "expected `:` after field `{name_str}`"),
            None => return compiler_error!("expected `:` after field `{name_str}`"),
        }

        // Type tokens (up to `,`)
        let ty = toks.collect_until_comma();

        let (json_name, has_default, skip_serializing_if) = match parse_attrs(&attrs) {
            Ok(attrs) => (
                attrs.rename.unwrap_or(format!("{name_str:?}")),
                attrs.has_default,
                attrs.skip_serializing_if,
            ),
            Err(tt) => return Err(tt),
        };

        fields.push(ParsedField {
            name: name_str,
            name_span,
            ty,
            json_name,
            has_default,
            skip_serializing_if,
        });
    }

    Ok(fields)
}

// ---- Variant parsing ----

fn parse_variants(group: Group) -> Result<Vec<ParsedVariant>, TokenStream> {
    let mut toks = Tokens::new(group.stream());
    let mut variants = Vec::new();

    loop {
        // Attributes
        let mut attrs: Vec<TokenTree> = Vec::new();
        loop {
            match toks.peek() {
                Some(TokenTree::Punct(p)) if p.as_char() == '#' => {
                    attrs.push(toks.next().unwrap());
                    match toks.next() {
                        Some(t @ TokenTree::Group(_)) => attrs.push(t),
                        Some(other) => return compiler_error!(other, "expected `[...]` after `#`"),
                        None => return compiler_error!("unexpected end of input after `#`"),
                    }
                }
                _ => break,
            }
        }

        if toks.peek().is_none() {
            break;
        }

        let name_ident = toks.next_ident()?;
        let name_str = name_ident.to_string();
        let name_span = name_ident.span();

        // Named fields `{ ... }`, tuple `( ... )`, or unit
        let fields = match toks.peek() {
            Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Brace => {
                let g = match toks.next() {
                    Some(TokenTree::Group(g)) => g,
                    Some(other) => {
                        return compiler_error!(other, "internal error: expected `{{...}}`")
                    }
                    None => return compiler_error!("internal error: unexpected end of input"),
                };
                let f = parse_named_fields(g)?;
                VariantFields::Named(f)
            }
            Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Parenthesis => {
                let g = match toks.next() {
                    Some(TokenTree::Group(g)) => g,
                    Some(other) => {
                        return compiler_error!(other, "internal error: expected `(...)`")
                    }
                    None => return compiler_error!("internal error: unexpected end of input"),
                };
                let mut inner = Tokens::new(g.stream());
                let ty = inner.collect_until_comma();
                if ty.is_empty() {
                    return compiler_error!(
                        name_ident,
                        "tuple variants must have exactly one field (variant `{name_str}`)"
                    );
                }
                if inner.peek().is_some() {
                    return compiler_error!(
                        name_ident,
                        "only single-value tuple variants are supported by nanojson-derive (variant `{name_str}`)"
                    );
                }
                VariantFields::Tuple(ty)
            }
            _ => VariantFields::Unit,
        };

        // Skip an explicit discriminant (`= expr`) and the trailing comma.
        while let Some(tt) = toks.next() {
            if matches!(&tt, TokenTree::Punct(p) if p.as_char() == ',') {
                break;
            }
        }

        let json_name = match parse_attrs(&attrs)?.rename {
            Some(rename) => rename,
            None => format!("{name_str:?}"),
        };

        variants.push(ParsedVariant {
            name: name_str,
            name_span,
            fields,
            json_name,
        });
    }

    Ok(variants)
}

// ---- Top-level parse ----

pub(crate) fn parse_item(input: TokenStream) -> Result<ParsedItem, TokenStream> {
    let mut toks = Tokens::new(input);

    // Skip any outer attributes (e.g. #[derive(...)])
    loop {
        match toks.peek() {
            Some(TokenTree::Punct(p)) if p.as_char() == '#' => {
                toks.next();
                toks.next(); // consume the `[...]`
            }
            _ => break,
        }
    }

    toks.skip_visibility();

    // struct or enum
    let kw = toks.next_ident()?;
    let kw_str = kw.to_string();
    if kw_str != "struct" && kw_str != "enum" {
        return compiler_error!(kw, "nanojson-derive only supports `struct` and `enum`");
    }

    let name_ident = toks.next_ident()?;
    let name_str = name_ident.to_string();
    let name_span = name_ident.span();

    // Optional generics
    let generics = toks.collect_generics()?;

    // Skip where clause if present
    if let Some(TokenTree::Ident(i)) = toks.peek() {
        if i.to_string() == "where" {
            // consume until `{`
            loop {
                match toks.peek() {
                    Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Brace => break,
                    None => return compiler_error!("unexpected end of input in where clause"),
                    _ => {
                        toks.next();
                    }
                }
            }
        }
    }

    // Body `{ ... }`
    let body = match toks.next() {
        Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Brace => g,
        Some(other) => return compiler_error!(other, "expected `{{...}}` body"),
        None => return compiler_error!("expected `{{...}}` body"),
    };

    let kind = match kw_str.as_str() {
        "struct" => ItemKind::Struct(parse_named_fields(body)?),
        "enum" => ItemKind::Enum(parse_variants(body)?),
        _ => return compiler_error!(kw, "nanojson-derive: unexpected keyword `{kw_str}`"),
    };

    Ok(ParsedItem {
        name: name_str,
        name_span,
        generics,
        kind,
    })
}
