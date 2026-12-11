"""Python version of js/slivar-functions.js, for use with `--py`.

The functions take the same arguments and give the same answers as the
JavaScript ones. slivar-rs runs them natively; see docs/python.md for the part of
Python that is accepted.
"""

config = {"min_GQ": 20, "min_AB": 0.20, "min_DP": 6, "min_male_X_GQ": 10, "min_male_X_DP": 6}


def hq(kid, mom, dad, is_x=False):
    """High-quality genotypes in all three samples."""
    return hq1(kid, is_x) and hq1(mom, is_x) and hq1(dad, is_x)


def hq1(sample, is_x=False):
    male_x = is_x and sample.sex == "male"
    gq = config["min_male_X_GQ"] if male_x else config["min_GQ"]
    dp = config["min_male_X_DP"] if male_x else config["min_DP"]

    if sample.unknown or sample.GQ < gq:
        return False
    if sample.AD[0] + sample.AD[1] < dp:
        return False
    if sample.hom_ref:
        return sample.AB < 0.02
    if sample.het:
        return config["min_AB"] <= sample.AB <= 1 - config["min_AB"]
    return sample.AB > 0.98


def denovo(kid, mom, dad):
    # check genotypes match expected pattern
    if not (kid.het and mom.hom_ref and dad.hom_ref):
        return False
    if not hq(kid, mom, dad):
        return False
    return mom.AD[1] + dad.AD[1] < 2


def x_denovo(kid, mom, dad):
    if not (kid.alts >= 1 and mom.hom_ref and dad.hom_ref and kid.AB > 0.3):
        return False
    if not hq(kid, mom, dad, True):
        return False
    if kid.sex != "male":
        return False
    return mom.AD[1] + dad.AD[1] < 2


def uniparent_disomy(kid, mom, dad):
    if kid.DP < 10 or mom.DP < 10 or dad.DP < 10:
        return False
    if kid.GQ < 20 or mom.GQ < 20 or dad.GQ < 20:
        return False
    if not (hq1(kid) and hq1(mom) and hq1(dad)):
        return False
    return (kid.alts == 0 or kid.alts == 2) and ((mom.alts == 2 and dad.alts == 0) or (mom.alts == 0 and dad.alts == 2))


def recessive(kid, mom, dad):
    return kid.hom_alt and mom.het and dad.het and hq(kid, mom, dad)


def x_recessive(kid, mom, dad):
    return (mom.het and kid.AB > 0.75 and dad.hom_ref and kid.alts >= 1 and hq(kid, mom, dad, True)
            and kid.sex == "male" and mom.AB > config["min_AB"] and mom.AB < 1 - config["min_AB"])


def solo_ch_het_side(sample):
    """Heterozygous (one side of a compound het); a hemizygous call to the first alternate (a father on X) counts too."""
    return (sample.het or (sample.hemi and sample.GT[0] == 1)) and hq1(sample)


def comphet_side(kid, mom, dad):
    return (kid.het and solo_ch_het_side(mom) != solo_ch_het_side(dad) and (mom.alts != 2 or mom.hemi)
            and (dad.alts != 2 or dad.hemi) and solo_ch_het_side(kid) and hq1(mom) and hq1(dad))


def fake_auto_dom(kid, mom, dad):
    """Assumes that mom and kid are affected."""
    return kid.het and mom.het and dad.hom_ref and hq(mom, dad, kid)


# functions to be used with --family-expr

def segregating_dominant_x(s):
    # internal: called after checking sample quality, and on X
    if not s.affected:
        return hq1(s, True) and s.hom_ref

    if s.sex == "male":
        for kid in s.kids:
            # kids of an affected dad must be affected
            if not kid.affected:
                return False
        # mom of an affected male must be affected if she is het
        if "mom" in s and not (s.mom.affected == s.mom.het):
            return False
        if "mom" in s and not hq1(s.mom, True):
            return False
        if "dad" in s and not hq1(s.dad, True):
            return False
        return (s.hom_alt or s.het) and hq1(s, True)

    if s.sex != "female":
        return False
    # this block enforces inherited dominant, but does not find de novos
    if "mom" in s or "dad" in s:
        if not (("mom" in s and s.mom.affected and s.mom.het) or ("dad" in s and s.dad.affected and s.dad.het)):
            return False
        if "dad" in s and not hq1(s.dad, True):
            return False
        if "mom" in s and not hq1(s.mom, True):
            return False
    return s.het and hq1(s, True)


def hom_ref(s):
    return s and s.hom_ref and hq1(s)


def hom_ref_parent(s):
    return "dad" in s and s.dad.hom_ref and "mom" in s and s.mom.hom_ref


def segregating_dominant(s):
    if variant.CHROM == "chrX" or variant.CHROM == "X":
        return segregating_dominant_x(s)
    if not hq1(s):
        return False
    if s.affected:
        return s.het
    return s.hom_ref and s.AB < 0.01


def segregating_recessive_x(s):
    # internal: called after checking sample quality, and on X
    if s.sex == "female":
        return s.affected == s.hom_alt
    elif s.sex == "male":
        if s.affected and s.het and hom_ref_parent(s):
            return False
        return s.affected == (s.het or s.hom_alt)
    else:
        return False


def segregating_recessive(s):
    if not hq1(s):
        return False
    if variant.CHROM == "chrX" or variant.CHROM == "X":
        return segregating_recessive_x(s)
    if s.affected:
        return s.hom_alt
    return s.het or s.hom_ref


def parents_x_dn_or_homref(s):
    if "mom" not in s:
        return False
    if "dad" not in s:
        return False
    return ((hom_ref(s.mom) or (s.mom and segregating_denovo_x(s.mom)))
            and (hom_ref(s.dad) or (s.dad and segregating_denovo_x(s.dad))))


def segregating_denovo_x(s):
    # internal: called from segregating_denovo; the variant is on chrX
    if s.sex == "female":
        # in this sample the variant may not appear de novo, but a transmitted
        # de novo must not be ruled out, so the parents are checked
        if s.affected:
            return s.het and hq1(s) and parents_x_dn_or_homref(s)
        return s.hom_ref
    if s.sex == "male":
        if s.affected:
            return (s.het or s.hom_alt) and parents_x_dn_or_homref(s)
        return s.hom_ref
    return False


def affected_het_leaf(s):
    # check if a sample that is het has a parent who is also het without a parent
    if "mom" in s and not affected_het_leaf(s.mom):
        return False
    if "dad" in s and not affected_het_leaf(s.dad):
        return False
    return True


def segregating_denovo(s):
    if not hq1(s):
        return False
    if not s.affected:
        return s.hom_ref
    if s.hom_alt:
        return False
    if not (s.het and config["min_AB"] <= s.AB <= 1 - config["min_AB"]):
        return False
    # so far this is segregating dominant; somewhere there must be a
    # mendelian violation
    return "mom" in s and "dad" in s
